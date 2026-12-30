//! The audited primitives of a guild's queue: each changes the guild's
//! [`GuildQueue`](crate::music::guild_queue::GuildQueue) under a
//! [`QueueGuard`] and records what it did.
//!
//! 🔑 The primitives edit the list and record; they never wait on the player.
use crate::music::door::Saved;
use crate::music::{
    audit::{track_ref_of, Action, AddAt},
    guild_queue::{GuildQueue, NewBlock, NewEntry, Place},
    ops::add_at,
    player::PlaySource,
    playing::PlayingTrack,
    policy::Playing,
    turn::Turn,
    view::{QueueEntry, QueueView, Requester, SeekOutcome, TrackGone},
    QueueGuard,
};
use crate::saved_song::SavedSong;
use crack_common::errors::CrackedError;
use crack_testing::{Matched, ResolvedTrack};
use crack_types::ytdl_for_url;
use serenity::all::{ChannelId, UserId};
use songbird::input::AuxMetadata;
use std::time::Duration;

pub use crate::music::guild_queue::{Lifted, PutDown};
pub use crate::music::songbird_player::{play_clip_beside_queue, play_theme_beside_queue};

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

/// Give `new` the turn's standing.
fn stamp_all(turn: &Turn, new: &mut [NewEntry]) {
    for n in new {
        turn.stamp(&mut n.entry);
    }
}

/// The new block `turn` adds `new` in.
fn block_on(turn: &Turn, new: &[NewEntry]) -> NewBlock {
    NewBlock {
        owner: turn.owner(),
        ..NewBlock::of(new)
    }
}

/// Queue one entry at the back, as a block of its own.
fn push_one(queue: &GuildQueue, turn: &Turn, new: NewEntry) -> Vec<QueueEntry> {
    let mut new = vec![new];
    stamp_all(turn, &mut new);
    queue.push_back(block_on(turn, &new), new).1
}

/// Queue one entry at index 1, as a block of its own.
fn insert_one_next(queue: &GuildQueue, turn: &Turn, new: NewEntry) -> Vec<QueueEntry> {
    let mut new = vec![new];
    stamp_all(turn, &mut new);
    queue.insert_at(1, block_on(turn, &new), new).1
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
    turn: &Turn,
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
    stamp_all(turn, &mut built);
    let entries = guard.queue().push_back(block_on(turn, &built), built).1;
    record_add(guard, &entries, AddAt::Back).await;
    Ok(Inserted { entries })
}

/// Queue one chunk of a playlist at `at`, in the playlist's block.
///
/// `block` is `None` for the first chunk, which makes the block at `at`
/// (labelled `label`, owned by `turn`'s owner, `loading`); later chunks
/// pass the id this returned and land after the block's last track, however
/// much was queued in between. The block stays `loading` until
/// [`ListLoad`] ends it.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. Takes no ctx and so cannot log; its caller sends the play-log
/// messages.
pub async fn enqueue_resolved_tracks_into(
    guard: &QueueGuard,
    turn: &Turn,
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
    stamp_all(turn, &mut built);
    let queue = guard.queue();
    let (block, entries) = match block {
        Some(block) => (block, queue.append_to(block, built)),
        None => {
            let mut new = block_on(turn, &built);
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

/// A run of tracks that belong in one block, as a saved queue is rebuilt. A
/// block made for it is owned by its first track's turn.
pub struct SavedRun {
    /// The block's id in the saved queue. Runs sharing one join one block,
    /// adjacent or not; `None` is a block of its own.
    pub saved_block: Option<uuid::Uuid>,
    pub label: String,
    /// Each with the place in the song it is still to start at.
    pub tracks: Vec<(ResolvedTrack<'static>, Turn, Option<Duration>)>,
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
        let mut first = None;
        for (resolved, turn, start_at) in &run.tracks {
            match build_track(resolved, &http_client) {
                Ok(track) => {
                    let mut new = track.0;
                    let length = new.entry.duration();
                    new.entry.start_at = start_at.filter(|at| length.is_none_or(|l| *at < l));
                    turn.stamp(&mut new.entry);
                    first.get_or_insert(turn);
                    built.push(new);
                },
                Err(e) => tracing::warn!("Failed to enqueue {}: {e}", resolved.get_url()),
            }
        }
        let Some(first) = first else {
            continue;
        };
        match run.saved_block.and_then(|saved| live.get(&saved).copied()) {
            Some(block) => added.extend(queue.push_back_into(block, built)),
            None => {
                let new = NewBlock {
                    owner: first.owner(),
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
        turn: &Turn,
        tracks: Vec<ResolvedTrack<'static>>,
        http_client: reqwest::Client,
    ) -> Result<Inserted, CrackedError> {
        let (block, inserted) = enqueue_resolved_tracks_into(
            guard,
            turn,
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
    turn: &Turn,
    track: ResolvedTrack<'static>,
    http_client: reqwest::Client,
) -> Result<QueueEntry, CrackedError> {
    let built = build_track(&track, &http_client)?;
    let queue = guard.queue();
    // Three or more entries once added: the new one goes to index 1.
    let mut added = if queue.len() >= 2 {
        insert_one_next(queue, turn, built.0)
    } else {
        push_one(queue, turn, built.0)
    };
    record_add(guard, &added, AddAt::Front).await;
    added
        .pop()
        .ok_or_else(|| CrackedError::Other("the track was not queued"))
}

/// One track to queue, with how to play it. Made by [`new_track`].
pub struct QueuedTrack(NewEntry);

impl QueuedTrack {
    /// The entry readers will see, and how it is played.
    pub(crate) fn into_new_entry(self) -> NewEntry {
        self.0
    }

    /// The track was picked by a search, and `how`.
    #[must_use]
    pub(crate) fn matched(mut self, how: Matched) -> Self {
        self.0.entry.matched = Some(how);
        self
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

/// Drop everything from `from` onward, stopping each track. Used by `/clear`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn clear_from(guard: &QueueGuard, from: usize) {
    let removed = guard.queue().drain(from..usize::MAX);
    record_clear(guard, removed).await;
}

/// [`clear_from`] after [`door::empty`](crate::music::door::empty): the songs
/// that arrived since stay.
pub async fn clear_from_saved(guard: &QueueGuard, from: usize, saved: &Saved) -> usize {
    let removed = guard
        .queue()
        .drain_if(from..usize::MAX, |entry| !saved.stays(entry));
    record_clear(guard, removed).await;
    removed
}

async fn record_clear(guard: &QueueGuard, removed: usize) {
    if removed > 0 {
        guard.record(Action::Clear { removed }).await;
    }
}

/// Take `owner`'s own songs out of the queue, in play order, the playing one
/// as `playing` says.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "a move uses the `_in` form, its room asked first")
)]
pub(crate) async fn lift(guard: &QueueGuard, owner: UserId, playing: Playing) -> Lifted {
    let room = guard.room().await;
    lift_in(guard, room, owner, playing)
}

/// [`lift`] with the [`QueueGuard::room`] already asked: it waits for nothing,
/// so what leaves the list reaches the caller. So too the other `_in` forms.
pub(crate) fn lift_in(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    owner: UserId,
    playing: Playing,
) -> Lifted {
    let (lifted, gone) = guard.queue().lift(owner, playing);
    if !gone.is_empty() {
        guard.record_in(
            room,
            Action::Lift {
                owner,
                tracks: gone.iter().map(track_ref_of).collect(),
            },
        );
    }
    lifted
}

/// The songs [`lift`] would take, copied: they stay where they are, as an
/// image of `owner`'s queue. `locked` holds for any image of theirs already
/// there.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "a move uses the `_in` form, its room asked first")
)]
pub(crate) async fn copy(
    guard: &QueueGuard,
    owner: UserId,
    locked: bool,
    playing: Playing,
) -> Lifted {
    let room = guard.room().await;
    copy_in(guard, room, owner, locked, playing)
}

pub(crate) fn copy_in(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    owner: UserId,
    locked: bool,
    playing: Playing,
) -> Lifted {
    let (copied, marked) = guard.queue().copy(owner, locked, playing);
    if !marked.is_empty() {
        guard.record_in(
            room,
            Action::Image {
                owner,
                tracks: marked.iter().map(track_ref_of).collect(),
                locked,
            },
        );
    }
    copied
}

/// Fetch the song playing as entry `id`, which `owner`'s queue is finishing:
/// see [`GuildQueue::fetch_playing`].
pub(crate) fn fetch_in(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    owner: UserId,
    id: uuid::Uuid,
) -> Option<SavedSong> {
    let (song, gone) = guard.queue().fetch_playing(owner, id)?;
    if let Some(entry) = gone {
        guard.record_in(
            room,
            Action::Lift {
                owner,
                tracks: vec![track_ref_of(&entry)],
            },
        );
    }
    Some(song)
}

/// Make what is playing `owner`'s own again: the entry `finishing`, or an
/// image of `next`, the first song about to be put down. `true`: it is that
/// song, which is then not to be put down.
pub(crate) fn reclaim_playing_in(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    owner: UserId,
    finishing: Option<uuid::Uuid>,
    next: Option<&SavedSong>,
) -> bool {
    let reclaimed = match finishing {
        Some(id) => guard.queue().reclaim_entry(owner, id),
        None => next.and_then(|song| guard.queue().reclaim_image(owner, song)),
    };
    let Some((entry, image)) = reclaimed else {
        return false;
    };
    if image {
        guard.record_in(
            room,
            Action::PutDown {
                owner,
                tracks: vec![track_ref_of(&entry)],
            },
        );
    }
    true
}

/// Remove the waiting songs of `owner`'s image; returns how many.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
pub(crate) async fn end_image(guard: &QueueGuard, owner: UserId) -> usize {
    let room = guard.room().await;
    end_image_in(guard, room, owner, false)
}

/// [`end_image`], the room asked first. `moved`: the queue the image copies is
/// being put down here.
pub(crate) fn end_image_in(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    owner: UserId,
    moved: bool,
) -> usize {
    let gone = guard.queue().end_image(owner, moved);
    record_image_end(guard, room, owner, &gone);
    gone.len()
}

/// [`end_image_in`] for an image nobody locked: a locked one stays.
pub(crate) fn end_loose_image_in(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    owner: UserId,
) -> usize {
    let gone = guard.queue().end_loose_image(owner);
    record_image_end(guard, room, owner, &gone);
    gone.len()
}

fn record_image_end(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    owner: UserId,
    gone: &[QueueEntry],
) {
    if !gone.is_empty() {
        guard.record_in(
            room,
            Action::EndImage {
                owner,
                tracks: gone.iter().map(track_ref_of).collect(),
            },
        );
    }
}

/// Queue `songs` at the back on `turn`, in one block labelled `label`.
/// Nothing is looked up: the caller fills the places returned.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "a move uses the `_in` form, its room asked first")
)]
pub(crate) async fn put_down(
    guard: &QueueGuard,
    turn: &Turn,
    label: &str,
    songs: &[SavedSong],
) -> PutDown {
    let room = guard.room().await;
    put_down_in(guard, room, turn, label, songs)
}

pub(crate) fn put_down_in(
    guard: &QueueGuard,
    room: Option<ChannelId>,
    turn: &Turn,
    label: &str,
    songs: &[SavedSong],
) -> PutDown {
    let (put, added) = guard.queue().put_down(turn, label, songs);
    if !added.is_empty() {
        let owner = match turn.owner() {
            Requester::User(user) => user,
            // As autoplay is stored.
            Requester::Auto => UserId::new(1),
        };
        guard.record_in(
            room,
            Action::PutDown {
                owner,
                tracks: added.iter().map(track_ref_of).collect(),
            },
        );
    }
    put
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
pub async fn shuffle_behind_current(guard: &QueueGuard) -> usize {
    // Fewer than two upcoming tracks cannot be reordered, and are not recorded.
    let count = guard.queue().shuffle_upcoming();
    if count >= 2 {
        guard.record(Action::Shuffle { count }).await;
    }
    count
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
    record_stop(guard, removed).await;
}

/// [`stop_queue`] after [`door::empty`](crate::music::door::empty): the songs
/// that arrived since stay.
pub async fn stop_queue_saved(guard: &QueueGuard, saved: &Saved) -> usize {
    let removed = guard.queue().stop_if(|entry| !saved.stays(entry));
    record_stop(guard, removed).await;
    removed
}

async fn record_stop(guard: &QueueGuard, removed: usize) {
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
    turn: &Turn,
    track: QueuedTrack,
    _preload: Option<Duration>,
) -> PlayingTrack {
    let id = track.id();
    let queue = guard.queue();
    let added = push_one(queue, turn, track.0);
    record_add(guard, &added, AddAt::Back).await;
    PlayingTrack::of_queue_entry(queue.clone(), id)
}

/// Queue one track at the back. Used by autoplay in the global track-end
/// handler.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn enqueue_track_back(
    guard: &QueueGuard,
    turn: &Turn,
    mut track: QueuedTrack,
) -> QueueEntry {
    turn.stamp(&mut track.0.entry);
    let entry = track.0.entry.clone();
    let added = push_one(guard.queue(), turn, track.0);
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
    if let Some(skipped) = queue.skip_current(guard.actor().user()) {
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

#[cfg(test)]
mod test {
    use crack_types::QueryType;

    use super::*;
    use crate::music::audit::Actor;
    use crate::music::audit::{AuditEvent, BotReason, TrackRef};
    use crate::music::guild_queue::Queues;
    use crate::music::guild_queue::Reservation;
    use crate::music::ops::test_support::*;
    use crate::music::player::{FakeCall, PlayLink, Player, PlayerFactory};
    use crate::music::turn::Turn;
    use crate::music::view::{Requester, Standing};
    use crate::music::{MusicData, PlaybackOwner};
    use crate::saved_song::SavedSong;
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
        assert!(queue.fill(reserved.id(), new).is_some());
        queue.settled().await;
        let calls = fake.calls();
        let play = calls
            .iter()
            .position(|c| matches!(c, FakeCall::Play { .. }))
            .expect("the filled track played");
        assert_eq!(calls.get(play + 1), Some(&FakeCall::Pause), "{calls:?}");
        assert!(queue.paused());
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
        let inserted = enqueue_resolved_tracks_back(
            &guard,
            &turn(Requester::Auto),
            tracks,
            reqwest::Client::new(),
        )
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
        let inserted = enqueue_resolved_tracks_back(
            &guard,
            &turn(Requester::Auto),
            tracks,
            reqwest::Client::new(),
        )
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
        load.add(
            &guard,
            &turn(Requester::Auto),
            playlist_tracks(&["c1a", "c1b"]),
            http.clone(),
        )
        .await
        .unwrap();
        drop(guard);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        enqueue_resolved_tracks_back(
            &guard,
            &turn(Requester::Auto),
            playlist_tracks(&["foreign"]),
            http.clone(),
        )
        .await
        .unwrap();
        drop(guard);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        load.add(
            &guard,
            &turn(Requester::Auto),
            playlist_tracks(&["c2a"]),
            http,
        )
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
        load.add(
            &guard,
            &turn(Requester::Auto),
            playlist_tracks(&["a", "b"]),
            reqwest::Client::new(),
        )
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
        load.add(
            &guard,
            &turn(Requester::Auto),
            playlist_tracks(titles),
            reqwest::Client::new(),
        )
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
        use crate::music::remote::{Requester as Shown, TrackSummary};
        let data = test_music_data();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let auto = enqueue_track_back(
            &guard,
            &turn(Requester::Auto),
            new_track(
                PlaySource::url("https://example.invalid/a"),
                Some(titled("Auto Pick")),
                None,
            ),
        )
        .await;
        let asked = enqueue_resolved_track_next(
            &guard,
            &turn(Requester::User(UserId::new(7))),
            ResolvedTrack::new(QueryType::VideoLink("https://example.invalid/b".to_owned()))
                .with_metadata(titled("Asked For"))
                .with_user_id(UserId::new(7)),
            reqwest::Client::new(),
        )
        .await
        .unwrap();
        drop(guard);

        let entries = data.queues.get(GUILD).entries();
        let s: Vec<TrackSummary> = entries.iter().map(TrackSummary::from).collect();

        let by_id = |id| s.iter().find(|t| t.id == id).expect("summarized");
        assert_eq!(by_id(auto.id).title.as_deref(), Some("Auto Pick"));
        assert!(matches!(by_id(auto.id).requester, Some(Shown::Auto)));
        assert_eq!(by_id(asked.id).title.as_deref(), Some("Asked For"));
        assert!(matches!(
            by_id(asked.id).requester,
            Some(Shown::User(u)) if u == UserId::new(7)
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
        let track = enqueue_resolved_track_next(
            &guard,
            &turn(Requester::User(UserId::new(7))),
            ResolvedTrack::new(QueryType::VideoLink(
                "https://example.invalid/next".to_owned(),
            ))
            .with_metadata(titled("Hit That"))
            .with_user_id(UserId::new(7)),
            reqwest::Client::new(),
        )
        .await
        .expect("queued");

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

        let titled_track = enqueue_track_back(
            &guard,
            &turn(Requester::Auto),
            new_track(
                PlaySource::url("https://example.invalid/a"),
                Some(titled("Want You Bad")),
                None,
            ),
        )
        .await;
        let untitled_track = enqueue_track_back(
            &guard,
            &turn(Requester::Auto),
            new_track(PlaySource::url("https://example.invalid/b"), None, None),
        )
        .await;

        assert_eq!(titled_track.title(), Some("Want You Bad"));
        assert_eq!(titled_track.requester_id(), Some(UserId::new(1)));
        assert!(untitled_track.meta.is_none());
    }

    /// A ready track `who` asked for.
    fn asked_by(who: u64, title: &str) -> QueuedTrack {
        let url = format!("https://example.invalid/{title}");
        new_track(
            PlaySource::url(url),
            Some(titled(title)),
            Some(UserId::new(who)),
        )
    }

    /// Each entry's requester and standing, then each block's owner.
    fn whose(data: &MusicData) -> (Vec<(Option<Requester>, Standing)>, Vec<Requester>) {
        let queue = data.queues.get(GUILD);
        let entries = queue.entries();
        let blocks = queue.blocks();
        (
            entries.iter().map(|e| (e.requester, e.standing)).collect(),
            blocks.iter().map(|b| b.owner).collect(),
        )
    }

    /// The queue one way of adding made, and the places it still holds.
    type Added = (&'static str, MusicData, (Vec<Reservation>, Option<PutDown>));

    /// Run every function that adds songs on `turn`, each on a queue of its
    /// own, with songs `who` asked for.
    async fn added_every_way(make: fn() -> Turn, who: u64) -> Vec<Added> {
        use crate::music::ops;
        use crack_types::QueryType::VideoLink;
        let resolved = |title: &str| {
            let url = format!("https://example.invalid/{title}");
            ResolvedTrack::new(VideoLink(url))
                .with_metadata(titled(title))
                .with_user_id(UserId::new(who))
        };
        let song = |title: &str| SavedSong {
            link: Some(format!("https://example.invalid/{title}")),
            track: Some(title.to_owned()),
            ..SavedSong::default()
        };
        let words = SavedSong {
            track: Some("only words".to_owned()),
            ..SavedSong::default()
        };
        let http = reqwest::Client::new();
        let mut done = Vec::new();
        let ways = [
            "track back",
            "playing back",
            "tracks back",
            "tracks into",
            "track next",
            "saved runs",
            "put down",
            "reserve",
            "reserve many",
        ];
        for way in ways {
            let turn = make();
            let data = test_music_data();
            let g = guard(&data).await;
            let mut held = Vec::new();
            let mut put = None;
            match way {
                "track back" => {
                    enqueue_track_back(&g, &turn, asked_by(who, "a")).await;
                },
                "playing back" => {
                    enqueue_playing_back(&g, &turn, asked_by(who, "a"), None).await;
                },
                "tracks back" => {
                    enqueue_resolved_tracks_back(&g, &turn, vec![resolved("a")], http.clone())
                        .await
                        .unwrap();
                },
                "tracks into" => {
                    let mut load = ListLoad::new(data.queues.get(GUILD), "l", Place::Back);
                    for title in ["a", "b"] {
                        load.add(&g, &turn, vec![resolved(title)], http.clone())
                            .await
                            .unwrap();
                    }
                },
                "track next" => {
                    enqueue_resolved_track_next(&g, &turn, resolved("a"), http.clone())
                        .await
                        .unwrap();
                },
                "saved runs" => {
                    let run = SavedRun {
                        saved_block: None,
                        label: "l".to_owned(),
                        tracks: vec![(resolved("a"), turn, None)],
                    };
                    enqueue_saved_runs(&g, vec![run], &mut Default::default(), http.clone()).await;
                },
                "put down" => {
                    put = Some(put_down(&g, &turn, "l", &[song("a"), words.clone()]).await);
                },
                "reserve" => {
                    held.push(ops::reserve(&g, &turn, "a".into(), Place::Back).await);
                },
                _ => {
                    let songs = vec!["a".into(), "b".into()];
                    held = ops::reserve_many(&g, &turn, "l".into(), songs, Place::Back).await;
                },
            }
            drop(g);
            // A place dropped unfilled is given up, so the places go back too.
            done.push((way, data, (held, put)));
        }
        done
    }

    #[tokio::test]
    async fn every_way_of_adding_takes_the_turns_standing_and_owner() {
        const BOB: UserId = UserId::new(7);
        let bob = Requester::User(BOB);
        let auto = Requester::Auto;
        // A person's turn makes every entry theirs, whatever its track says;
        // on the others, who asked stays on the entry.
        type Way = (fn() -> Turn, bool, Requester, Standing);
        let turns: [Way; 4] = [
            (|| Turn::own(BOB), true, bob, Standing::Own),
            (|| Turn::bought(BOB), true, bob, Standing::Bought),
            (Turn::house, false, auto, Standing::House),
            (
                || Turn::resumed(Requester::Auto, Standing::Image { locked: true }),
                false,
                auto,
                Standing::Image { locked: true },
            ),
        ];
        // The tracks say somebody else asked, or that autoplay picked them.
        for ((make, claims, owner, standing), who) in
            turns.into_iter().flat_map(|way| [(way, 8), (way, 1)])
        {
            for (way, data, _places) in added_every_way(make, who).await {
                let (entries, blocks) = whose(&data);
                let asked = match way {
                    // Nothing but the turn says whose these are.
                    "put down" | "reserve" | "reserve many" => owner,
                    _ if claims => owner,
                    _ => Requester::from_stored(UserId::new(who)),
                };
                for entry in &entries {
                    assert_eq!(*entry, (Some(asked), standing), "{way}");
                }
                assert!(!blocks.is_empty(), "{way}");
                assert!(blocks.iter().all(|b| *b == owner), "{way}: {blocks:?}");
            }
        }
    }

    /// `Own` changes nothing of an entry: autoplay's stays nobody's.
    #[tokio::test]
    async fn a_resumed_autoplay_pick_stays_the_houses() {
        let data = test_music_data();
        let g = guard(&data).await;
        let turn = Turn::resumed(Requester::Auto, Standing::Own);
        let pick = new_track(PlaySource::url("https://example.invalid/a"), None, None);
        enqueue_track_back(&g, &turn, pick).await;
        assert_eq!(whose(&data).0, [(Some(Requester::Auto), Standing::House)]);
    }
}
