//! Picking the music queue back up after a restart (#595). Spec:
//! docs/superpowers/specs/2026-10-09-queue-resume-design.md
//!
//! Shutdown puts people's shelves away ([`shelf_shutdown`]) and writes each
//! playing guild's queue down ([`queue_shutdown`]); the guild-create handler
//! claims it and, if it is worth it, rejoins and rebuilds the queue
//! ([`queue_resume_guild`], run from the guild-create handler).
//!
//! A person's songs are in two places meanwhile, on their shelf and in the
//! rows. [`restore`] agrees with the shelves on which of the two they come
//! from, so that each comes back once.

use crate::commands::music::gp_persist::vc_members;
use crate::commands::music_utils::{join_permitted, set_global_handlers_with};
use crate::db::queue_snapshot::claim;
use crate::db::queue_snapshot::{save_all, QueueNote, QueueSnapshot, SnapshotTrack};
use crate::errors::CrackedError;
use crate::guild::operations::GuildSettingsOperations;
use crate::messaging::courier::{post, Destination};
use crate::messaging::message::CrackedMessage;
use crate::messaging::render::RenderCx;
use crate::messaging::status::{note_command_channel, show_now_playing_after};
use crate::messaging::transport::{DiscordTransport, Transport};
use crate::music::audit::{Actor, BotReason};
use crate::music::ops::{pause_on, repeat_on};
use crate::music::perms::ensure_can_join;
use crate::music::queue::{self, enqueue_saved_runs, SavedRun};
use crate::music::PlaybackOwner;
use crate::Data;
use crack_music::music::homecoming::{self, Goes, Was};
use crack_music::music::pick_up::{resume_point, PickUp, REWIND};
use crack_music::music::shelf::{InSlot, Slots};
use crack_music::music::turn::Turn;
use crack_music::music::view::{BlockView, Playback, QueueEntry, Requester, SeekOutcome, Standing};
use crack_music::music::voice::VoiceState;
use crack_testing::ResolvedTrack;
use crack_types::SavedTrack;
use poise::serenity_prelude::Context as SerenityContext;
use serenity::all::{ChannelId, GenericChannelId, Guild, GuildId, MessageId, UserId};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// (position, paused, looping) of the current track; a driver that did not
/// answer reads as just started, playing, not on repeat.
pub(crate) fn read_state(info: Option<Playback>) -> (Duration, bool, bool) {
    match info {
        Some(i) => (i.position, i.paused, i.looping),
        None => (Duration::ZERO, false, false),
    }
}

/// Position and repeat belong to the current track alone; `paused` is the
/// playback's. When the current track did not make it into the snapshot, the
/// next one starts from the top and does not loop.
pub(crate) fn current_state(
    first_kept: bool,
    state: (Duration, bool, bool),
) -> (Duration, bool, bool) {
    let (position, paused, looping) = state;
    if first_kept {
        (position, paused, looping)
    } else {
        (Duration::ZERO, paused, false)
    }
}

/// One entry's row, or `None` when a resume could not play it: no metadata,
/// or no source URL (a local file, an attachment that never resolved).
pub(crate) fn keep(entry: QueueEntry) -> Option<SnapshotTrack> {
    // A reservation cannot survive a restart: nothing to play yet.
    if entry.pending {
        return None;
    }
    let requester = entry.requester_id().map(|u| u.get() as i64);
    let standing = entry.standing;
    let start_at_ms = entry.start_at.map(|at| at.as_millis() as i64);
    let meta = entry.meta?;
    let url = meta.source_url.filter(|u| !u.is_empty())?;
    Some(SnapshotTrack {
        url,
        title: meta.title,
        artist: meta.artist,
        duration_secs: meta.duration.map(|d| d.as_secs() as i64),
        requester,
        thumbnail: meta.thumbnail,
        block: None,
        block_label: None,
        block_owner: None,
        standing,
        queue: None,
        note: QueueNote::Unsaid,
        start_at_ms,
    })
}

/// Whose own song `row` is.
fn own_of(row: &SnapshotTrack) -> Option<UserId> {
    match row.requester {
        Some(id) if id > 1 && row.standing == Standing::Own => Some(UserId::new(id as u64)),
        _ => None,
    }
}

/// Write on an own song's row which of its requester's queues it is part of,
/// as their shelf has it. `steady`: the server's lease is held, so the shelf
/// and the list agree.
fn note_queue(slots: &Slots, guild: GuildId, steady: bool, row: &mut SnapshotTrack) {
    let Some(owner) = own_of(row) else {
        return;
    };
    match slots.in_slot(owner) {
        // Nothing of theirs is on a shelf.
        InSlot::Unread => {},
        InSlot::Read(Some((there, id))) if there == guild => row.queue = Some(id),
        InSlot::Read(_) if !steady => row.note = QueueNote::Unknown,
        InSlot::Read(_) => row.note = QueueNote::Beside,
    }
}

/// Who a block belongs to, as a row stores it (`Auto` is user 1).
fn owner_id(owner: Requester) -> i64 {
    match owner {
        Requester::Auto => 1,
        Requester::User(u) => u.get() as i64,
    }
}

/// `row` with the block it was queued in written on it.
pub(crate) fn in_block(mut row: SnapshotTrack, block: &BlockView) -> SnapshotTrack {
    row.block = Some(block.id);
    row.block_label = Some(block.label.clone());
    row.block_owner = Some(owner_id(block.owner));
    row
}

/// The kept rows in order, and whether the current track (index 0) is among
/// them.
pub(crate) fn gather(per_handle: Vec<Option<SnapshotTrack>>) -> (Vec<SnapshotTrack>, bool) {
    let first_kept = matches!(per_handle.first(), Some(Some(_)));
    (per_handle.into_iter().flatten().collect(), first_kept)
}

/// The guild's queue as a [`QueueSnapshot`]. `None` when there is nothing a
/// resume could play, or when a `/gp` game owns the guild (its own resume
/// brings it back).
pub(crate) async fn snapshot_call(
    data: &Data,
    guild: GuildId,
    voice: ChannelId,
) -> Option<QueueSnapshot> {
    if data.gp_is_active(guild) {
        return None;
    }
    // With the lease no song moves between the list and a shelf while the two
    // are read. Without it the rows say less, and the room still comes back.
    let lease = data.lock_queue(
        guild,
        data.playback_owner(guild),
        Actor::bot(BotReason::Resume),
    );
    let lease = tokio::time::timeout(LEASE_WAIT, lease)
        .await
        .ok()
        .and_then(Result::ok);
    // One read of the queue (never called under the call's lock): the position
    // is the first entry's own, not whatever a skip made current in between.
    let queue = data.queue(guild);
    let (view, info) = queue.view_and_playback().await;
    if view.is_empty() {
        return None;
    }
    // Read just after the view; an entry that left or arrived in between has
    // no block here and is saved as a block of its own.
    let blocks = queue.blocks();
    let block_of = |id| blocks.iter().find(|b| b.remaining.contains(&id));
    let per_entry: Vec<_> = view
        .entries
        .into_iter()
        .map(|e| {
            let block = block_of(e.id);
            let mut row = keep(e)?;
            note_queue(&data.slots, guild, lease.is_some(), &mut row);
            Some(match block {
                Some(block) => in_block(row, block),
                None => row,
            })
        })
        .collect();
    drop(lease);
    let (tracks, first_kept) = gather(per_entry);
    if tracks.is_empty() {
        return None;
    }
    let (position, paused, looping) = current_state(first_kept, read_state(info));
    let (status, last_command) = {
        let slot = data.status_slot(guild);
        let slot = slot.lock().await;
        (slot.message, slot.last_command_channel)
    };
    let text = data
        .get_music_channel(guild)
        .await
        .or(last_command)
        .or(status.map(|s| s.channel));
    Some(QueueSnapshot {
        guild_id: guild.get() as i64,
        voice_channel_id: voice.get() as i64,
        text_channel_id: text.map(|c| c.get() as i64),
        status_channel_id: status.map(|s| s.channel.get() as i64),
        status_message_id: status.map(|s| s.id.get() as i64),
        position_ms: position.as_millis() as i64,
        paused,
        looping,
        autoplay: data.get_autoplay(guild).await,
        tracks,
    })
}

/// Stop saving queues for absences, note what every active one has left and
/// write the shelves, for `budget` at most.
pub async fn shelf_shutdown(data: &Data, budget: Duration) {
    let music = data.music_data();
    let work = homecoming::stand_down(&music);
    if tokio::time::timeout(budget, work).await.is_err() {
        tracing::warn!("queue: not every shelf was written within {budget:?}");
    }
}

/// Write down every playing guild's queue, for the resume after this
/// shutdown. Bounded by `budget`: on timeout nothing is written rather than a
/// partial set. A no-op without a database.
pub async fn queue_shutdown(data: &Data, budget: Duration) {
    let Some(pool) = data.database_pool.clone() else {
        return;
    };
    let work = async {
        let mut pending = Vec::new();
        for (guild, state) in data.voices.snapshot().await {
            let VoiceState::Connected(voice) = state else {
                continue;
            };
            pending.push(async move { snapshot_call(data, guild, voice).await });
        }
        let snapshots: Vec<QueueSnapshot> = futures::future::join_all(pending)
            .await
            .into_iter()
            .flatten()
            .collect();
        if snapshots.is_empty() {
            return;
        }
        match save_all(&pool, &snapshots).await {
            Ok(()) => tracing::info!("queue: {} queue(s) saved for the restart", snapshots.len()),
            Err(e) => tracing::warn!("queue: saving queues at shutdown: {e}"),
        }
    };
    if tokio::time::timeout(budget, work).await.is_err() {
        tracing::warn!("queue: saving queues did not finish within {budget:?}; none saved");
    }
}

/// How long a snapshot waits for a server's lease.
const LEASE_WAIT: Duration = Duration::from_secs(1);

/// How long a resume waits for a server's lease, people's shelves held.
const RESUME_LEASE_WAIT: Duration = Duration::from_secs(10);

pub const QUEUE_RESUME_WINDOW_SECS: i64 = 300;

/// What to do with a claimed snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumePlan {
    Resume,
    /// Down longer than [`QUEUE_RESUME_WINDOW_SECS`]: the room has moved on.
    TooLate,
    /// Nobody (but bots) in the voice channel to hear it.
    Empty,
    /// A `/gp` game owns the guild.
    GameRunning,
}

pub(crate) fn plan(age_secs: i64, listeners: usize, game_running: bool) -> ResumePlan {
    if game_running {
        ResumePlan::GameRunning
    } else if age_secs > QUEUE_RESUME_WINDOW_SECS {
        ResumePlan::TooLate
    } else if listeners == 0 {
        ResumePlan::Empty
    } else {
        ResumePlan::Resume
    }
}

fn resolved(t: &SnapshotTrack) -> ResolvedTrack<'static> {
    let saved = SavedTrack::from_secs(
        t.url.clone(),
        t.title.clone(),
        t.artist.clone(),
        t.duration_secs,
    );
    let mut r = ResolvedTrack::from_saved(&saved);
    if let Some(m) = r.metadata.as_mut() {
        m.thumbnail = t.thumbnail.clone();
    }
    match t.requester {
        Some(id) if id > 0 => r.with_user_id(UserId::new(id as u64)),
        _ => r,
    }
}

/// The block a saved track belongs in: its saved id, owner and label. A track
/// with no block of its own is owned by its requester (autoplay without one)
/// and labelled by its title, else its link.
fn run_of(t: &SnapshotTrack) -> SavedRun {
    let label = t
        .block_label
        .clone()
        .or_else(|| t.title.clone())
        .unwrap_or_else(|| t.url.clone());
    SavedRun {
        saved_block: t.block,
        label,
        tracks: vec![track_of(t)],
    }
}

/// `t` as a run holds it.
fn track_of(t: &SnapshotTrack) -> (ResolvedTrack<'static>, Turn, Option<Duration>) {
    let start_at = t
        .start_at_ms
        .map(|ms| Duration::from_millis(ms.max(0) as u64));
    (resolved(t), turn_of(t), start_at)
}

/// The turn `t` goes back on: its block's owner, else its requester.
fn turn_of(t: &SnapshotTrack) -> Turn {
    let owner = match t.block_owner.or(t.requester) {
        Some(id) if id > 1 => Requester::User(UserId::new(id as u64)),
        _ => Requester::Auto,
    };
    Turn::resumed(owner, t.standing)
}

/// `tracks` as runs: neighbours of one saved block share a run, a track with
/// no block is a run of its own.
fn runs_of(tracks: &[SnapshotTrack]) -> Vec<SavedRun> {
    let mut runs: Vec<SavedRun> = Vec::new();
    for t in tracks {
        match runs.last_mut() {
            Some(last) if t.block.is_some() && last.saved_block == t.block => {
                last.tracks.push(track_of(t));
            },
            _ => runs.push(run_of(t)),
        }
    }
    runs
}

/// What `rows` say of each requester's songs.
fn claims(rows: &[SnapshotTrack]) -> Vec<(UserId, Was)> {
    let mut claims: HashMap<UserId, Was> = HashMap::new();
    for row in rows {
        let Some(owner) = own_of(row) else {
            continue;
        };
        claims.entry(owner).or_insert(match (row.queue, row.note) {
            (Some(id), _) => Was::Queue(id),
            (None, QueueNote::Unsaid) => Was::Unsaid,
            (None, QueueNote::Unknown) => Was::Unknown,
            (None, QueueNote::Beside) => Was::Beside,
        });
    }
    claims.into_iter().collect()
}

/// What `goes` says of the one whose own song `row` is.
fn goes_of(row: &SnapshotTrack, goes: &HashMap<UserId, Goes>) -> Option<Goes> {
    own_of(row).and_then(|owner| goes.get(&owner).copied())
}

/// The rows that go back into the list, each as it goes: someone's own as
/// `goes` says, the playing one like the others.
fn returning(rows: &[SnapshotTrack], goes: &HashMap<UserId, Goes>) -> Vec<SnapshotTrack> {
    rows.iter()
        .filter_map(|row| {
            let mut row = row.clone();
            match goes_of(&row, goes) {
                Some(Goes::Not) => return None,
                Some(Goes::Image) => row.standing = Standing::Image { locked: false },
                _ => {},
            }
            Some(row)
        })
        .collect()
}

/// Rebuild the queue from `snapshot`, as the bot. One guard for the
/// whole rebuild, so nothing interleaves with it: the current track, sought to
/// just before where it was (a failed seek has removed it, so it goes back in
/// fresh and plays from the top), then the rest, then repeat and paused.
/// Autoplay last, after the guard, so a refill cannot race the rebuild.
///
/// The tracks are in play order and go back in that order, each into the block
/// it was saved in (tracks of one block join it however far apart they are).
///
/// People's shelves are held meanwhile, and say which of their songs go back
/// ([`homecoming`]). Returns how many songs that was.
pub(crate) async fn restore<F, Fut>(
    data: &Data,
    guild: GuildId,
    snapshot: &QueueSnapshot,
    seek: F,
) -> Result<usize, CrackedError>
where
    F: FnOnce(uuid::Uuid, Duration) -> Fut,
    Fut: Future<Output = SeekOutcome>,
{
    if snapshot.tracks.is_empty() {
        return Ok(0);
    }
    let claims = claims(&snapshot.tracks);
    // Before the lease: no shelf is waited for under one.
    let mut homecoming = homecoming::hold(&data.music_data(), &claims).await;
    let lease = data.lock_queue(guild, PlaybackOwner::Free, Actor::bot(BotReason::Resume));
    // Given up, nothing has changed: the queues stay parked.
    let guard = tokio::time::timeout(RESUME_LEASE_WAIT, lease)
        .await
        .map_err(|_| CrackedError::Other("the server's queue stayed busy"))??;
    // All of them before anything is added.
    let goes: HashMap<_, _> = claims
        .iter()
        .map(|&(owner, was)| (owner, homecoming.goes(&guard, owner, was)))
        .collect();
    let tracks = returning(&snapshot.tracks, &goes);
    // The place and the repeat are the first row's: not the next one's.
    let first = snapshot.tracks.first();
    let first_back = first.is_some_and(|row| goes_of(row, &goes) != Some(Goes::Not));
    let http = data.http_client.clone();
    // Saved block id -> the block made here for it.
    let mut live = HashMap::new();
    if let Some((first, rest)) = tracks.split_first() {
        let current =
            enqueue_saved_runs(&guard, vec![run_of(first)], &mut live, http.clone()).await;
        let position = Duration::from_millis(snapshot.position_ms.max(0) as u64);
        if let Some(entry) = current.entries.first().filter(|_| first_back) {
            let id = entry.id;
            // With no known length there is no end to count back from, and the
            // seek is tried all the same: it falls back to the top if it fails.
            let length = entry.duration().filter(|d| !d.is_zero());
            let to = match resume_point(position, length.or(Some(Duration::MAX))) {
                PickUp::At(to) => Some(to),
                // Nearly done is not played again from the top.
                PickUp::Over => Some(position.saturating_sub(REWIND)),
                PickUp::FromTheTop => None,
            };
            if let Some(to) = to {
                if seek(id, to).await == SeekOutcome::Failed {
                    tracing::warn!("queue: resuming at {to:?} failed; playing from the top");
                    // songbird may not have removed it yet; either way, it goes.
                    // `false`: songbird already dropped it, which is as good.
                    queue::remove_by_id(&guard, id).await;
                    // Its block went with it, if it was alone in it.
                    live.clear();
                    enqueue_saved_runs(&guard, vec![run_of(first)], &mut live, http.clone()).await;
                }
            }
        }
        enqueue_saved_runs(&guard, runs_of(rest), &mut live, http).await;
    }
    homecoming.done(&guard);
    if snapshot.looping && first_back && !tracks.is_empty() {
        if let Err(e) = repeat_on(&guard, Some(true)).await {
            tracing::warn!("queue: restoring repeat in {guild} failed: {e:?}");
        }
    }
    if snapshot.paused && !tracks.is_empty() {
        if let Err(e) = pause_on(&guard).await {
            tracing::warn!("queue: restoring pause in {guild} failed: {e:?}");
        }
    }
    drop(guard);
    data.set_autoplay(guild, snapshot.autoplay).await;
    Ok(tracks.len())
}

pub(crate) async fn retire_old_status(
    transport: &dyn Transport,
    guild: GuildId,
    s: &QueueSnapshot,
) {
    let (Some(channel), Some(id)) = (s.status_channel_id, s.status_message_id) else {
        return;
    };
    let (channel, id) = (
        GenericChannelId::new(channel as u64),
        MessageId::new(id as u64),
    );
    if let Err(e) = transport.clear_components(channel, id).await {
        tracing::warn!("queue: taking the buttons off the pre-restart status in {guild}: {e:?}");
    }
}

pub(crate) async fn announce_resumed(
    data: &Data,
    transport: &dyn Transport,
    guild: GuildId,
    s: &QueueSnapshot,
    put_back: usize,
) -> Option<(GenericChannelId, MessageId)> {
    // Nothing came back: there is nothing to pick up.
    if put_back == 0 {
        return None;
    }
    let text = s.text_channel_id?;
    let text = GenericChannelId::new(text as u64);
    note_command_channel(data, guild, text).await;
    post(
        data,
        transport,
        Destination::Channel(text),
        &CrackedMessage::QueueResumed,
        &RenderCx::now(),
    )
    .await
}

/// Bring back the guild's queue if one was written down at the last shutdown.
/// Runs from the guild-create handler after `/gp`'s resume; the claim makes a
/// later reconnect's call a quick no.
pub async fn queue_resume_guild(data: &Data, ctx: &SerenityContext, guild: &Guild) {
    let Some(pool) = data.database_pool.as_ref() else {
        return;
    };
    let guild_id = guild.id;
    let claimed = match claim(pool, guild_id.get() as i64).await {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("queue: claiming the saved queue in {guild_id}: {e}");
            return;
        },
    };
    let snapshot = claimed.snapshot;
    let transport: Arc<dyn Transport> = Arc::new(DiscordTransport::of(ctx));
    retire_old_status(&*transport, guild_id, &snapshot).await;
    let voice = ChannelId::new(snapshot.voice_channel_id as u64);
    let me = ctx.cache.current_user().id;
    match plan(
        claimed.age_secs,
        vc_members(guild, voice, me),
        data.gp_is_active(guild_id),
    ) {
        ResumePlan::Resume => {},
        other => {
            tracing::info!("queue: not resuming the queue in {guild_id}: {other:?}");
            return;
        },
    }
    let permit = match ensure_can_join(&ctx.cache, guild_id, voice) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("queue: cannot rejoin {voice} in {guild_id} to resume: {e}");
            return;
        },
    };
    let _voice = match join_permitted(&data.music_data(), permit).await {
        Ok(voice) => voice,
        Err(e) => {
            tracing::warn!("queue: rejoining {voice} in {guild_id} to resume: {e}");
            return;
        },
    };
    let text = snapshot
        .text_channel_id
        .map(|c| GenericChannelId::new(c as u64))
        .unwrap_or_else(|| GenericChannelId::new(voice.get()));
    set_global_handlers_with(ctx, Arc::new(data.clone()), guild_id, text).await;
    tracing::info!(
        "queue: resuming {} track(s) in {guild_id}",
        snapshot.tracks.len()
    );
    // The rebuild waits on a seek; the guild-create handler does not.
    let (data, http, cache) = (data.clone(), ctx.http.clone(), ctx.cache.clone());
    tokio::spawn(async move {
        let own_queue = data.queue(guild_id);
        let restored = restore(&data, guild_id, &snapshot, |id, to| {
            let own_queue = own_queue.clone();
            async move { queue::seek_current(&own_queue, id, to).await }
        })
        .await;
        let put_back = match restored {
            Ok(put_back) => put_back,
            Err(e) => {
                tracing::warn!("queue: rebuilding the queue in {guild_id}: {e}");
                return;
            },
        };
        let anchor = announce_resumed(&data, &*transport, guild_id, &snapshot, put_back).await;
        if put_back > 0 {
            show_now_playing_after(&data, http, cache, guild_id, anchor).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::ops::test_support::{turn, GUILD};
    use crate::music::{
        audit::{Actor, BotReason},
        queue, PlaybackOwner,
    };
    use crack_music::music::view::{Requester, Standing};
    use serenity::all::{GenericChannelId, MessageId, UserId};
    use uuid::Uuid;

    const VC: ChannelId = ChannelId::new(10);

    use crate::messaging::test_support::{FakeTransport, Op};
    use crate::messaging::transport::TransportError;

    fn with_status(channel: Option<i64>, id: Option<i64>) -> QueueSnapshot {
        let mut s = snap(0, false, false, false);
        s.status_channel_id = channel;
        s.status_message_id = id;
        s
    }

    #[tokio::test]
    async fn the_old_status_message_loses_its_buttons() {
        let t = FakeTransport::default();
        retire_old_status(&t, GUILD, &with_status(Some(30), Some(500))).await;
        assert_eq!(t.ops(), vec![Op::ClearComponents(30, 500)]);
    }

    #[tokio::test]
    async fn no_status_message_nothing_to_retire() {
        let t = FakeTransport::default();
        retire_old_status(&t, GUILD, &with_status(None, None)).await;
        retire_old_status(&t, GUILD, &with_status(Some(30), None)).await;
        assert!(t.ops().is_empty());
    }

    /// Review Focus 5.
    #[tokio::test]
    async fn retiring_a_status_message_that_is_gone_carries_on() {
        let t = FakeTransport::default();
        *t.edit_error.lock().unwrap() = Some(TransportError::Other("Unknown Message".into()));
        retire_old_status(&t, GUILD, &with_status(Some(30), Some(500))).await;
        assert_eq!(t.ops(), vec![Op::ClearComponents(30, 500)]);
    }

    #[tokio::test]
    async fn the_resume_is_announced_in_the_text_channel() {
        let data = Data::default();
        let t = FakeTransport::default();
        let anchor = announce_resumed(&data, &t, GUILD, &snap(0, false, false, false), 1).await;
        assert_eq!(
            anchor,
            Some((GenericChannelId::new(20), MessageId::new(1000)))
        );
        assert_eq!(t.ops(), vec![Op::Send(20)]);
        assert_eq!(
            t.texts(),
            vec!["♻️ Back after a restart — picking up where we left off.".to_string()]
        );
        assert_eq!(
            data.status_slot(GUILD).lock().await.last_command_channel,
            Some(GenericChannelId::new(20)),
            "the status and later notices land there too"
        );
    }

    #[tokio::test]
    async fn no_text_channel_no_announce() {
        let data = Data::default();
        let t = FakeTransport::default();
        let mut s = snap(0, false, false, false);
        s.text_channel_id = None;
        assert_eq!(announce_resumed(&data, &t, GUILD, &s, 1).await, None);
        assert!(t.ops().is_empty());
    }

    fn meta(n: usize, url: Option<&str>) -> songbird::input::AuxMetadata {
        songbird::input::AuxMetadata {
            title: Some(format!("t{n}")),
            artist: Some(format!("a{n}")),
            duration: Some(Duration::from_secs(100 + n as u64)),
            source_url: url.map(str::to_string),
            ..Default::default()
        }
    }

    /// Queue `tracks` (url, requester) on an offline guild.
    async fn queued(tracks: &[(Option<&str>, Option<u64>)]) -> Data {
        let data = Data::default();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
            .await
            .unwrap();
        for (i, (url, who)) in tracks.iter().enumerate() {
            let t = queue::new_track(
                crack_music::music::player::PlaySource::url(format!("https://example.invalid/{i}")),
                Some(meta(i, *url)),
                who.map(UserId::new),
            );
            let added_on = turn(who.map_or(Requester::Auto, |id| {
                Requester::from_stored(UserId::new(id))
            }));
            queue::enqueue_playing_back(&guard, &added_on, t, None).await;
        }
        data
    }

    fn pb(position_secs: u64, paused: bool, looping: bool) -> Playback {
        Playback {
            position: Duration::from_secs(position_secs),
            play_time: Duration::ZERO,
            playing: !paused,
            paused,
            looping,
        }
    }

    #[test]
    fn state_reads_position_paused_and_repeat() {
        assert_eq!(
            read_state(Some(pb(61, true, true))),
            (Duration::from_secs(61), true, true)
        );
        assert_eq!(
            read_state(Some(pb(5, false, false))),
            (Duration::from_secs(5), false, false)
        );
        assert_eq!(read_state(None), (Duration::ZERO, false, false));
        // Each flag alone, so swapping the two cannot pass.
        assert_eq!(
            read_state(Some(pb(0, true, false))),
            (Duration::ZERO, true, false)
        );
        assert_eq!(
            read_state(Some(pb(0, false, true))),
            (Duration::ZERO, false, true)
        );
    }

    #[tokio::test]
    async fn a_snapshot_holds_the_queue_in_order_with_requesters() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = queued(&[
                (Some("https://www.youtube.com/watch?v=a"), Some(100)),
                (Some("https://www.youtube.com/watch?v=b"), None),
            ])
            .await;
            crate::messaging::status::note_command_channel(&data, GUILD, GenericChannelId::new(20))
                .await;
            let s = snapshot_call(&data, GUILD, VC).await.expect("a queue");
            let blocks = data.queue(GUILD).blocks();
            assert_eq!(s.guild_id, GUILD.get() as i64);
            assert_eq!(s.voice_channel_id, VC.get() as i64);
            assert_eq!(s.text_channel_id, Some(20));
            assert_eq!(
                s.tracks,
                vec![
                    SnapshotTrack {
                        url: "https://www.youtube.com/watch?v=a".into(),
                        title: Some("t0".into()),
                        artist: Some("a0".into()),
                        duration_secs: Some(100),
                        requester: Some(100),
                        thumbnail: None,
                        block: Some(blocks[0].id),
                        block_label: Some("t0".into()),
                        block_owner: Some(100),
                        standing: Standing::Own,
                        queue: None,
                        note: QueueNote::Unsaid,
                        start_at_ms: None,
                    },
                    SnapshotTrack {
                        url: "https://www.youtube.com/watch?v=b".into(),
                        title: Some("t1".into()),
                        artist: Some("a1".into()),
                        duration_secs: Some(101),
                        // `new_track` records a missing requester as user 1.
                        requester: Some(1),
                        thumbnail: None,
                        block: Some(blocks[1].id),
                        block_label: Some("t1".into()),
                        block_owner: Some(1),
                        standing: Standing::House,
                        queue: None,
                        note: QueueNote::Unsaid,
                        start_at_ms: None,
                    },
                ]
            );
        })
        .await
        .expect("the playback read is bounded");
    }

    /// Review Focus 2.
    #[tokio::test]
    async fn a_track_without_a_source_url_is_left_out() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = queued(&[
                (None, Some(100)),
                (Some("https://www.youtube.com/watch?v=b"), Some(200)),
            ])
            .await;
            let s = snapshot_call(&data, GUILD, VC).await.expect("one left");
            assert_eq!(s.tracks.len(), 1);
            assert_eq!(s.tracks[0].requester, Some(200));
            let data = queued(&[(None, Some(100))]).await;
            assert!(
                snapshot_call(&data, GUILD, VC).await.is_none(),
                "nothing playable"
            );
        })
        .await
        .expect("the playback read is bounded");
    }

    #[tokio::test]
    async fn an_empty_queue_has_no_snapshot() {
        let data = Data::default();
        assert!(snapshot_call(&data, GUILD, VC).await.is_none());
    }

    #[tokio::test]
    async fn the_status_message_on_screen_is_written_down() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = queued(&[(Some("https://www.youtube.com/watch?v=a"), Some(100))]).await;
            data.status_slot(GUILD).lock().await.message =
                Some(crate::messaging::status::StatusMessage {
                    channel: GenericChannelId::new(30),
                    id: MessageId::new(500),
                    phase: crate::messaging::status::Phase::Playing,
                });
            let s = snapshot_call(&data, GUILD, VC).await.unwrap();
            assert_eq!(
                (s.status_channel_id, s.status_message_id),
                (Some(30), Some(500))
            );
            assert_eq!(
                s.text_channel_id,
                Some(30),
                "no music or command channel: the status's"
            );
        })
        .await
        .expect("the playback read is bounded");
    }

    /// A `/gp` game owns the guild: its queue is not this module's to write.
    #[tokio::test]
    async fn a_guild_with_a_gp_game_is_not_snapshotted() {
        use crate::commands::music::gp_prompts::{GpCategories, GpCategory, GpPrompt};
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = queued(&[(Some("https://www.youtube.com/watch?v=a"), Some(100))]).await;
            assert!(
                snapshot_call(&data, GUILD, VC).await.is_some(),
                "control: no game"
            );
            data.gp_start(
                GUILD,
                UserId::new(100),
                "alice".into(),
                VC,
                GenericChannelId::new(20),
                GpCategories::from_choice(GpCategory::Nostalgia).unwrap(),
                vec![GpPrompt {
                    category: GpCategory::Nostalgia,
                    text: "x".into(),
                }],
                30,
                None,
                Default::default(),
                true,
                0,
            )
            .unwrap();
            assert!(data.gp_is_active(GUILD));
            assert!(snapshot_call(&data, GUILD, VC).await.is_none());
        })
        .await
        .expect("the playback read is bounded");
    }

    #[tokio::test]
    async fn the_command_channel_beats_the_status_channel_for_text() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = queued(&[(Some("https://www.youtube.com/watch?v=a"), Some(100))]).await;
            crate::messaging::status::note_command_channel(&data, GUILD, GenericChannelId::new(20))
                .await;
            data.status_slot(GUILD).lock().await.message =
                Some(crate::messaging::status::StatusMessage {
                    channel: GenericChannelId::new(30),
                    id: MessageId::new(500),
                    phase: crate::messaging::status::Phase::Playing,
                });
            let s = snapshot_call(&data, GUILD, VC).await.unwrap();
            assert_eq!(s.text_channel_id, Some(20));
            assert_eq!(s.status_channel_id, Some(30));
        })
        .await
        .expect("the playback read is bounded");
    }

    #[test]
    fn a_dropped_current_track_does_not_lend_its_position_to_the_next() {
        let state = (Duration::from_secs(61), true, true);
        assert_eq!(current_state(true, state), state);
        assert_eq!(current_state(false, state), (Duration::ZERO, true, false));
    }

    #[tokio::test]
    async fn a_snapshot_whose_current_track_was_dropped_keeps_the_rest() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = queued(&[
                (None, Some(100)),
                (Some("https://www.youtube.com/watch?v=b"), Some(200)),
            ])
            .await;
            let s = snapshot_call(&data, GUILD, VC).await.unwrap();
            // An offline call reads no playback, so position is pinned by the
            // pure `current_state` and `gather` tests, not here.
            assert_eq!(s.tracks.len(), 1);
        })
        .await
        .expect("the playback read is bounded");
    }

    fn row(n: usize) -> SnapshotTrack {
        SnapshotTrack {
            url: format!("u{n}"),
            title: None,
            artist: None,
            duration_secs: None,
            requester: None,
            thumbnail: None,
            block: None,
            block_label: None,
            block_owner: None,
            standing: Standing::Own,
            queue: None,
            note: QueueNote::Unsaid,
            start_at_ms: None,
        }
    }

    #[test]
    fn gather_says_whether_the_current_track_was_kept() {
        assert_eq!(gather(vec![None, Some(row(1))]), (vec![row(1)], false));
        assert_eq!(
            gather(vec![Some(row(0)), None, Some(row(2))]),
            (vec![row(0), row(2)], true)
        );
        assert_eq!(gather(vec![]), (vec![], false));
    }

    fn entry(meta: Option<songbird::input::AuxMetadata>, who: Option<Requester>) -> QueueEntry {
        QueueEntry::new(uuid::Uuid::nil(), meta, who)
    }

    fn by(id: u64) -> Option<Requester> {
        Some(Requester::from_stored(UserId::new(id)))
    }

    #[test]
    fn keep_needs_a_source_url() {
        assert_eq!(keep(entry(None, by(1))), None, "no metadata");
        assert_eq!(keep(entry(Some(meta(0, None)), by(1))), None);
        assert_eq!(keep(entry(Some(meta(0, Some(""))), by(1))), None);
        assert_eq!(
            keep(entry(Some(meta(3, Some("https://x/y"))), by(7))),
            Some(SnapshotTrack {
                url: "https://x/y".into(),
                title: Some("t3".into()),
                artist: Some("a3".into()),
                duration_secs: Some(103),
                requester: Some(7),
                thumbnail: None,
                block: None,
                block_label: None,
                block_owner: None,
                standing: Standing::Own,
                queue: None,
                note: QueueNote::Unsaid,
                start_at_ms: None,
            })
        );
    }

    /// Autoplay is stored as user 1; an unreadable requester as none.
    #[test]
    fn keep_stores_autoplay_as_one_and_unreadable_as_none() {
        let m = || Some(meta(0, Some("https://x/y")));
        assert_eq!(
            keep(entry(m(), Some(Requester::Auto))).unwrap().requester,
            Some(1)
        );
        assert_eq!(keep(entry(m(), None)).unwrap().requester, None);
    }

    #[test]
    fn keep_carries_the_thumbnail() {
        let mut m = meta(1, Some("https://x/y"));
        m.thumbnail = Some("https://img/1.jpg".into());
        assert_eq!(
            keep(entry(Some(m), None)).and_then(|t| t.thumbnail),
            Some("https://img/1.jpg".to_string())
        );
    }

    #[test]
    fn resolved_carries_the_thumbnail_into_the_metadata() {
        let mut t = row(1);
        t.thumbnail = Some("https://img/1.jpg".into());
        let r = resolved(&t);
        assert_eq!(
            r.metadata.and_then(|m| m.thumbnail),
            Some("https://img/1.jpg".to_string())
        );
    }

    #[test]
    fn a_restored_non_youtube_link_plays_from_where_it_was() {
        let mut t = row(1);
        t.url = "https://soundcloud.com/a/b".into();
        assert_eq!(resolved(&t).get_url(), "https://soundcloud.com/a/b");
    }

    #[test]
    fn a_row_without_a_thumbnail_key_reads_as_none() {
        let t: SnapshotTrack = serde_json::from_str(
            r#"{"url":"u","title":null,"artist":null,"duration_secs":null,"requester":null}"#,
        )
        .unwrap();
        assert_eq!(t.thumbnail, None);
    }

    #[test]
    fn the_decision() {
        assert_eq!(plan(10, 2, false), ResumePlan::Resume);
        assert_eq!(plan(10, 0, false), ResumePlan::Empty);
        assert_eq!(plan(400, 2, false), ResumePlan::TooLate);
        assert_eq!(plan(10, 2, true), ResumePlan::GameRunning);
        assert_eq!(
            plan(400, 0, true),
            ResumePlan::GameRunning,
            "the game first"
        );
        assert_eq!(
            plan(400, 0, false),
            ResumePlan::TooLate,
            "too late before empty"
        );
    }

    /// Review Focus 4.
    #[test]
    fn the_resume_window_is_inclusive_at_five_minutes() {
        assert_eq!(plan(300, 1, false), ResumePlan::Resume);
        assert_eq!(plan(301, 1, false), ResumePlan::TooLate);
    }

    fn saved(n: usize, requester: Option<i64>) -> SnapshotTrack {
        SnapshotTrack {
            url: format!("https://www.youtube.com/watch?v=s{n}"),
            title: Some(format!("s{n}")),
            artist: None,
            duration_secs: Some(200),
            requester,
            thumbnail: None,
            block: None,
            block_label: None,
            block_owner: None,
            standing: Standing::Own,
            queue: None,
            note: QueueNote::Unsaid,
            start_at_ms: None,
        }
    }

    fn snap(position_ms: i64, paused: bool, looping: bool, autoplay: bool) -> QueueSnapshot {
        QueueSnapshot {
            guild_id: GUILD.get() as i64,
            voice_channel_id: VC.get() as i64,
            text_channel_id: Some(20),
            status_channel_id: None,
            status_message_id: None,
            position_ms,
            paused,
            looping,
            autoplay,
            tracks: vec![saved(0, Some(100)), saved(1, Some(200)), saved(2, None)],
        }
    }

    /// What is queued now: (title, requester) in order.
    async fn now_queued(data: &Data) -> Vec<(String, u64)> {
        data.queue(GUILD)
            .view()
            .await
            .entries
            .iter()
            .map(|e| {
                (
                    e.title().unwrap().to_string(),
                    e.requester_id().unwrap().get(),
                )
            })
            .collect()
    }

    fn data_with_audit() -> (
        Data,
        tokio::sync::mpsc::Receiver<crate::music::audit::AuditEvent>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        (
            Data(Arc::new(crate::DataInner {
                audit_tx: Some(tx),
                ..Default::default()
            })),
            rx,
        )
    }

    #[tokio::test]
    async fn a_restore_rebuilds_the_queue_in_order_with_requesters() {
        let (data, _rx) = data_with_audit();
        restore(
            &data,
            GUILD,
            &snap(61_000, false, false, false),
            |_, _| async { SeekOutcome::Done },
        )
        .await
        .unwrap();
        assert_eq!(
            now_queued(&data).await,
            vec![("s0".into(), 100), ("s1".into(), 200), ("s2".into(), 1)]
        );
    }

    #[tokio::test]
    async fn the_current_track_is_sought_to_just_before_where_it_was() {
        let (data, _rx) = data_with_audit();
        let asked = std::sync::Mutex::new(None);
        restore(&data, GUILD, &snap(61_000, false, false, false), |_, to| {
            *asked.lock().unwrap() = Some(to);
            async { SeekOutcome::Done }
        })
        .await
        .unwrap();
        assert_eq!(*asked.lock().unwrap(), Some(Duration::from_millis(58_000)));
    }

    #[tokio::test]
    async fn no_seek_for_a_track_that_had_barely_started() {
        let (data, _rx) = data_with_audit();
        let asked = std::sync::Mutex::new(false);
        restore(&data, GUILD, &snap(4_999, false, false, false), |_, _| {
            *asked.lock().unwrap() = true;
            async { SeekOutcome::Done }
        })
        .await
        .unwrap();
        assert!(!*asked.lock().unwrap());
    }

    /// The 5 s threshold is inclusive: exactly 5 000 ms is sought (to 2 000).
    #[tokio::test]
    async fn exactly_five_seconds_is_sought() {
        let (data, _rx) = data_with_audit();
        let asked = std::sync::Mutex::new(None);
        restore(&data, GUILD, &snap(5_000, false, false, false), |_, to| {
            *asked.lock().unwrap() = Some(to);
            async { SeekOutcome::Done }
        })
        .await
        .unwrap();
        assert_eq!(*asked.lock().unwrap(), Some(Duration::from_millis(2_000)));
    }

    /// A song with no known length is sought all the same. One with seconds
    /// left is picked up where it was, not played whole again.
    #[tokio::test]
    async fn an_unknown_length_and_a_song_nearly_done_are_picked_up() {
        for (length, position_ms, sought) in [
            (None, 61_000, Some(58_000)),
            (Some(0), 61_000, Some(58_000)),
            (None, 4_000, None),
            (Some(200), 195_000, Some(192_000)),
            (Some(200), 4_000, None),
        ] {
            let (data, _rx) = data_with_audit();
            let mut snapshot = snap(position_ms, false, false, false);
            snapshot.tracks[0].duration_secs = length;
            let asked = std::sync::Mutex::new(None);
            restore(&data, GUILD, &snapshot, |_, to| {
                *asked.lock().unwrap() = Some(to);
                async { SeekOutcome::Done }
            })
            .await
            .unwrap();
            let want = sought.map(Duration::from_millis);
            assert_eq!(*asked.lock().unwrap(), want, "{length:?} {position_ms}");
            assert_eq!(now_queued(&data).await.len(), 3);
        }
    }

    /// Review Focus 3: songbird removes a track whose seek failed; the restore
    /// puts the song back first, fresh, rather than skipping it.
    #[tokio::test]
    async fn a_failed_seek_requeues_the_current_track_first() {
        let (data, _rx) = data_with_audit();
        let dead = std::sync::Mutex::new(None);
        restore(&data, GUILD, &snap(61_000, false, false, false), |id, _| {
            *dead.lock().unwrap() = Some(id);
            async { SeekOutcome::Failed }
        })
        .await
        .unwrap();
        let ids: Vec<_> = data
            .queue(GUILD)
            .view()
            .await
            .entries
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids.len(), 3, "the dead handle is gone, nothing doubled");
        assert_ne!(Some(ids[0]), *dead.lock().unwrap(), "a fresh track");
        assert_eq!(
            now_queued(&data).await,
            vec![("s0".into(), 100), ("s1".into(), 200), ("s2".into(), 1)]
        );
    }

    #[tokio::test]
    async fn a_timed_out_seek_leaves_the_track_where_it_is() {
        let (data, _rx) = data_with_audit();
        let first = std::sync::Mutex::new(None);
        restore(&data, GUILD, &snap(61_000, false, false, false), |id, _| {
            *first.lock().unwrap() = Some(id);
            async { SeekOutcome::TimedOut }
        })
        .await
        .unwrap();
        let ids: Vec<_> = data
            .queue(GUILD)
            .view()
            .await
            .entries
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(Some(ids[0]), *first.lock().unwrap());
        assert_eq!(ids.len(), 3);
    }

    #[tokio::test]
    async fn repeat_paused_and_autoplay_come_back() {
        let (data, mut rx) = data_with_audit();
        restore(&data, GUILD, &snap(0, true, true, true), |_, _| async {
            SeekOutcome::Done
        })
        .await
        .unwrap();
        let actions: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| e.action)
            .collect();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, crate::music::audit::Action::Repeat { on: true })),
            "{actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, crate::music::audit::Action::Pause)),
            "{actions:?}"
        );
        assert!(data.get_autoplay(GUILD).await);
        let (data, _rx) = data_with_audit();
        restore(&data, GUILD, &snap(0, false, false, false), |_, _| async {
            SeekOutcome::Done
        })
        .await
        .unwrap();
        assert!(!data.get_autoplay(GUILD).await);
    }

    #[tokio::test]
    async fn the_restore_is_recorded_as_the_bot_resuming() {
        let (data, mut rx) = data_with_audit();
        restore(&data, GUILD, &snap(0, false, false, false), |_, _| async {
            SeekOutcome::Done
        })
        .await
        .unwrap();
        let first = rx.try_recv().expect("an audit event");
        assert_eq!(first.actor.command(), "resume");
    }

    // ---- blocks ----

    fn round_robin_data() -> Data {
        Data(Arc::new(crate::DataInner {
            play_mode_default: crack_music::music::play_order::PlayMode::RoundRobin,
            ..Default::default()
        }))
    }

    /// Queue each `(owner, tracks)` at the back as one block; track `n` is
    /// `saved(n, owner)`.
    async fn queued_blocks(data: &Data, blocks: &[(i64, &[usize])]) {
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
            .await
            .unwrap();
        for (who, ns) in blocks {
            let tracks = ns
                .iter()
                .map(|n| resolved(&saved(*n, Some(*who))))
                .collect();
            let added_on = turn(Requester::from_stored(UserId::new(*who as u64)));
            queue::enqueue_resolved_tracks_back(&guard, &added_on, tracks, reqwest::Client::new())
                .await
                .unwrap();
        }
    }

    async fn titles(data: &Data) -> Vec<String> {
        data.queue(GUILD)
            .entries()
            .iter()
            .map(|e| e.title().unwrap().to_string())
            .collect()
    }

    /// Which entries share a block, as a list of title groups in block order.
    async fn grouping(data: &Data) -> Vec<(Requester, Vec<String>)> {
        let q = data.queue(GUILD);
        let by_id: std::collections::HashMap<_, _> = q
            .entries()
            .iter()
            .map(|e| (e.id, e.title().unwrap().to_string()))
            .collect();
        q.blocks()
            .iter()
            .map(|b| {
                (
                    b.owner,
                    b.remaining.iter().map(|id| by_id[id].clone()).collect(),
                )
            })
            .collect()
    }

    fn who(id: u64) -> Requester {
        Requester::User(UserId::new(id))
    }

    async fn restore_now(data: &Data, snapshot: &QueueSnapshot) {
        restore(data, GUILD, snapshot, |_, _| async { SeekOutcome::Done })
            .await
            .unwrap();
    }

    /// Review Focus 5: a row written before blocks existed.
    #[tokio::test]
    async fn old_rows_restore_as_one_block_per_track_in_order() {
        let data = Data::default();
        restore_now(&data, &snap(0, false, false, false)).await;
        assert_eq!(titles(&data).await, vec!["s0", "s1", "s2"]);
        assert_eq!(
            grouping(&data).await,
            vec![
                (who(100), vec!["s0".to_string()]),
                (who(200), vec!["s1".to_string()]),
                (Requester::Auto, vec!["s2".to_string()]),
            ]
        );
    }

    #[tokio::test]
    async fn blocks_survive_a_round_trip() {
        tokio::time::timeout(Duration::from_secs(5), async {
            // Round-robin interleaves the two blocks: s0 s3 s1 s2.
            let before = round_robin_data();
            queued_blocks(&before, &[(100, &[0, 1, 2]), (200, &[3])]).await;
            assert_eq!(titles(&before).await, vec!["s0", "s3", "s1", "s2"]);
            let snapshot = snapshot_call(&before, GUILD, VC).await.expect("a queue");
            assert_eq!(snapshot.tracks.len(), 4);
            let after = round_robin_data();
            restore_now(&after, &snapshot).await;
            assert_eq!(titles(&after).await, titles(&before).await);
            assert_eq!(grouping(&after).await, grouping(&before).await);
            assert_eq!(
                grouping(&after).await,
                vec![
                    (who(100), vec!["s0".into(), "s1".into(), "s2".into()]),
                    (who(200), vec!["s3".to_string()]),
                ]
            );
            let labels: Vec<_> = after
                .queue(GUILD)
                .blocks()
                .iter()
                .map(|b| b.label.clone())
                .collect();
            let was: Vec<_> = before
                .queue(GUILD)
                .blocks()
                .iter()
                .map(|b| b.label.clone())
                .collect();
            assert_eq!(labels, was);
        })
        .await
        .expect("the playback read is bounded");
    }

    /// The spec's worked example, with the turn ring moved on: after a1 the
    /// next turn is c's, which only play order can say.
    #[expect(
        clippy::disallowed_methods,
        reason = "ops::skip needs a connected voice; the test only moves the queue on"
    )]
    #[tokio::test]
    async fn a_round_robin_snapshot_keeps_whose_turn_is_next() {
        use crack_music::music::queue::force_skip_top_track;
        tokio::time::timeout(Duration::from_secs(5), async {
            let before = round_robin_data();
            queued_blocks(&before, &[(100, &[1, 2, 3]), (200, &[4]), (300, &[5, 6])]).await;
            assert_eq!(
                titles(&before).await,
                vec!["s1", "s4", "s5", "s2", "s6", "s3"]
            );
            let guard = before
                .lock_queue(GUILD, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
                .await
                .unwrap();
            force_skip_top_track(&guard).await.unwrap();
            drop(guard);
            // b1 is current; c1, a2, c2, a3 follow.
            let next = vec!["s4", "s5", "s2", "s6", "s3"];
            assert_eq!(titles(&before).await, next);
            let snapshot = snapshot_call(&before, GUILD, VC).await.expect("a queue");
            let saved_titles: Vec<_> = snapshot
                .tracks
                .iter()
                .map(|t| t.title.clone().unwrap())
                .collect();
            assert_eq!(saved_titles, next, "saved in play order, current first");
            let after = round_robin_data();
            restore_now(&after, &snapshot).await;
            assert_eq!(titles(&after).await, next);
        })
        .await
        .expect("the playback read is bounded");
    }

    /// A block split by another request (linear `/play next` does it) keeps
    /// its place in the list and is still one block.
    #[tokio::test]
    async fn tracks_of_one_block_apart_in_the_list_regroup_into_one_block() {
        let (x, y) = (Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2)));
        let mut snapshot = snap(0, false, false, false);
        snapshot.tracks = [(0, x, 100), (1, y, 200), (2, x, 100), (3, x, 100)]
            .iter()
            .map(|&(n, block, owner)| SnapshotTrack {
                block,
                block_label: Some(format!("block {}", block.unwrap().as_u128())),
                block_owner: Some(owner),
                ..saved(n, Some(owner))
            })
            .collect();
        let data = Data::default();
        restore_now(&data, &snapshot).await;
        assert_eq!(titles(&data).await, vec!["s0", "s1", "s2", "s3"]);
        let blocks = data.queue(GUILD).blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            grouping(&data).await,
            vec![
                (who(100), vec!["s0".into(), "s2".into(), "s3".into()]),
                (who(200), vec!["s1".to_string()]),
            ]
        );
        assert_eq!(blocks[0].label, "block 1");
        assert_eq!(blocks[1].label, "block 2");
    }

    /// A block's owner is its own, not the first track's requester.
    #[tokio::test]
    async fn a_blocks_owner_and_label_come_back_as_saved() {
        let mut snapshot = snap(0, false, false, false);
        snapshot.tracks = vec![SnapshotTrack {
            block: Some(Uuid::from_u128(7)),
            block_label: Some("the mix".into()),
            block_owner: Some(1),
            ..saved(0, Some(100))
        }];
        let data = Data::default();
        restore_now(&data, &snapshot).await;
        let blocks = data.queue(GUILD).blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].owner, Requester::Auto);
        assert_eq!(blocks[0].label, "the mix");
    }

    #[tokio::test]
    async fn pending_entries_are_not_saved() {
        use crack_music::music::{guild_queue::Place, ops::reserve};
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = Data::default();
            queued_blocks(&data, &[(100, &[0])]).await;
            let guard = data
                .lock_queue(GUILD, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
                .await
                .unwrap();
            let held = reserve(&guard, &turn(who(200)), "soon".into(), Place::Back).await;
            drop(guard);
            queued_blocks(&data, &[(300, &[2])]).await;
            assert_eq!(
                data.queue(GUILD).entries().len(),
                3,
                "control: it is in the list"
            );
            let snapshot = snapshot_call(&data, GUILD, VC).await.expect("a queue");
            let urls: Vec<_> = snapshot
                .tracks
                .iter()
                .map(|t| t.title.clone().unwrap())
                .collect();
            assert_eq!(urls, vec!["s0", "s2"]);
            drop(held);
        })
        .await
        .expect("the playback read is bounded");
    }

    #[tokio::test]
    async fn a_saved_block_carries_its_id_label_and_owner() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let data = Data::default();
            queued_blocks(&data, &[(100, &[0, 1]), (200, &[2])]).await;
            let s = snapshot_call(&data, GUILD, VC).await.expect("a queue");
            let blocks = data.queue(GUILD).blocks();
            assert_eq!(s.tracks[0].block, Some(blocks[0].id));
            assert_eq!(s.tracks[1].block, Some(blocks[0].id));
            assert_eq!(s.tracks[2].block, Some(blocks[1].id));
            assert_ne!(s.tracks[0].block, s.tracks[2].block);
            assert_eq!(s.tracks[0].block_label.as_deref(), Some("s0"));
            assert_eq!(s.tracks[0].block_owner, Some(100));
            assert_eq!(s.tracks[2].block_owner, Some(200));
        })
        .await
        .expect("the playback read is bounded");
    }

    /// The standing of each entry of the restored queue.
    async fn standings(data: &Data) -> Vec<Standing> {
        let queue = data.queue(GUILD);
        queue
            .view()
            .await
            .entries
            .iter()
            .map(|e| e.standing)
            .collect()
    }

    #[tokio::test]
    async fn an_old_snapshot_row_is_its_owners() {
        let old = r#"[
            {"url":"https://www.youtube.com/watch?v=a","title":"a","artist":null,
             "duration_secs":200,"requester":100},
            {"url":"https://www.youtube.com/watch?v=b","title":"b","artist":null,
             "duration_secs":200,"requester":1}]"#;
        let mut snapshot = snap(0, false, false, false);
        snapshot.tracks = serde_json::from_str(old).unwrap();
        let data = Data::default();
        restore_now(&data, &snapshot).await;
        assert_eq!(standings(&data).await, [Standing::Own, Standing::House]);
    }

    #[tokio::test]
    async fn a_bought_song_is_still_bought_after_a_restart() {
        let kinds = [
            Standing::Bought,
            Standing::Image { locked: true },
            Standing::Image { locked: false },
        ];
        // One block, so the rows after the first are rebuilt as one run.
        let mut snapshot = snap(0, false, false, false);
        for (track, standing) in snapshot.tracks.iter_mut().zip(kinds) {
            track.standing = standing;
            track.block = Some(Uuid::from_u128(3));
        }
        let data = Data::default();
        restore_now(&data, &snapshot).await;
        assert_eq!(standings(&data).await, kinds);
        // And it is written down again, as the database keeps it.
        let saved = snapshot_call(&data, GUILD, VC).await.expect("a queue");
        let json = serde_json::to_string(&saved.tracks).unwrap();
        let back: Vec<SnapshotTrack> = serde_json::from_str(&json).unwrap();
        assert_eq!(back.iter().map(|t| t.standing).collect::<Vec<_>>(), kinds);
    }
}

#[cfg(test)]
mod restart_tests;
