//! The songbird-touching reads of a guild's queue, as the plain types of
//! `music::view`. The `Call` lock is held only to clone handles; metadata and
//! the driver are read after it is released.
#![expect(
    clippy::disallowed_types,
    reason = "playing is the songbird player seam: the one place that reads handles and track states into music::view types"
)]

use crate::music::{
    ops::{SEEK_TIMEOUT, TRACK_INFO_TIMEOUT},
    queue::songbird_queue,
    track_data::{get_requesting_user, get_track_handle_metadata},
    view::{
        EndKind, Ending, Playback, QueueEntry, QueueView, Requester, SeekOutcome, SignalKind,
        TrackEnded, TrackGone, TrackSignal, Watch,
    },
};
use crack_common::failure::FailReason;
use futures::FutureExt;
use serenity::{all::ChannelId, async_trait};
use songbird::{
    tracks::{LoopState, PlayMode, TrackHandle, TrackState},
    Call, Event, EventContext, EventHandler, TrackEvent,
};
use std::{any::Any, panic::AssertUnwindSafe, sync::Arc, time::Duration};
use tokio::sync::Mutex;

/// The queue on `call`. No driver round trip.
pub async fn queue_view(call: &Arc<Mutex<Call>>) -> QueueView {
    let (channel, handles) = {
        let handler = call.lock().await;
        (
            handler.current_channel(),
            songbird_queue(&handler).current_queue(),
        )
    };
    view_of(channel, &handles).await
}

/// The view of `handles` on a channel. Reads only each track's own data, so it
/// is safe to call with the `Call` lock held.
pub(crate) async fn view_of(
    channel: Option<songbird::id::ChannelId>,
    handles: &[TrackHandle],
) -> QueueView {
    let mut entries = Vec::with_capacity(handles.len());
    for handle in handles {
        entries.push(entry_of(handle).await);
    }
    QueueView {
        channel: channel.map(|c| ChannelId::new(c.get())),
        entries,
    }
}

/// The playing track, if any.
pub async fn current_entry(call: &Arc<Mutex<Call>>) -> Option<QueueEntry> {
    let current = songbird_queue(&*call.lock().await).current()?;
    Some(entry_of(&current).await)
}

/// How many tracks are queued, the playing one included.
pub async fn queue_len(call: &Arc<Mutex<Call>>) -> usize {
    queued(&*call.lock().await)
}

/// How many tracks are queued on a call the caller has already locked, the
/// playing one included. Never locks: callers that hold the `Call` guard use
/// this, since [`queue_len`] would wait on their own lock.
#[must_use]
pub fn queued(call: &Call) -> usize {
    songbird_queue(call).len()
}

/// Whether a track is current on a call the caller has already locked. Never
/// locks, as [`queued`].
#[must_use]
pub fn has_current(call: &Call) -> bool {
    songbird_queue(call).current().is_some()
}

/// What the current track is doing. `None`: nothing is current, or the driver
/// did not answer within [`TRACK_INFO_TIMEOUT`].
pub async fn playback(call: &Arc<Mutex<Call>>) -> Option<Playback> {
    let current = songbird_queue(&*call.lock().await).current()?;
    playback_of_handle(&current).await
}

/// What track `id` is doing, if it is still the current track. A track that
/// has since been skipped reads as `None`, never as its successor's state.
pub async fn playback_of_entry(call: &Arc<Mutex<Call>>, id: uuid::Uuid) -> Option<Playback> {
    let current = songbird_queue(&*call.lock().await)
        .current()
        .filter(|t| t.uuid() == id)?;
    playback_of_handle(&current).await
}

/// The queue and what its first track is doing, from one read of the call:
/// the handles are cloned under one lock, and the playback comes from the very
/// handle that became `entries[0]`. `None` playback: the queue is empty, or the
/// driver did not answer within [`TRACK_INFO_TIMEOUT`].
pub async fn view_and_playback(call: &Arc<Mutex<Call>>) -> (QueueView, Option<Playback>) {
    let (channel, handles) = {
        let handler = call.lock().await;
        (
            handler.current_channel(),
            songbird_queue(&handler).current_queue(),
        )
    };
    let view = view_of(channel, &handles).await;
    let playback = match handles.first() {
        Some(first) => playback_of_handle(first).await,
        None => None,
    };
    (view, playback)
}

/// The playing track and what it is doing, from one handle. `None`: nothing is
/// current. The playback is `None` when the driver did not answer within
/// [`TRACK_INFO_TIMEOUT`].
pub async fn current_and_playback(
    call: &Arc<Mutex<Call>>,
) -> Option<(QueueEntry, Option<Playback>)> {
    let current = songbird_queue(&*call.lock().await).current()?;
    let entry = entry_of(&current).await;
    Some((entry, playback_of_handle(&current).await))
}

async fn playback_of_handle(handle: &TrackHandle) -> Option<Playback> {
    let state = tokio::time::timeout(TRACK_INFO_TIMEOUT, handle.get_info())
        .await
        .ok()?
        .ok()?;
    Some(playback_of(&state))
}

/// One handle's entry. Never panics, never errors: no metadata is `None`, an
/// unreadable requester is `None`.
pub(crate) async fn entry_of(handle: &TrackHandle) -> QueueEntry {
    let meta = get_track_handle_metadata(handle).await.ok();
    let requester = get_requesting_user(handle)
        .await
        .ok()
        .map(Requester::from_stored);
    QueueEntry {
        id: handle.uuid(),
        meta,
        requester,
    }
}

pub(crate) fn playback_of(state: &TrackState) -> Playback {
    Playback {
        position: state.position,
        play_time: state.play_time,
        playing: state.playing == PlayMode::Play,
        paused: state.playing == PlayMode::Pause,
        looping: state.loops == LoopState::Infinite,
    }
}

pub(crate) fn ending_of(state: &TrackState) -> Ending {
    let kind = match &state.playing {
        PlayMode::Stop => EndKind::Stopped,
        PlayMode::Errored(e) => EndKind::Failed {
            reason: FailReason::of(e),
            error: e.to_string(),
        },
        // `End`, and anything still running or paused (songbird's enum is
        // non-exhaustive): the track simply ran its course.
        _ => EndKind::Finished,
    };
    Ending {
        play_time: state.play_time,
        position: state.position,
        kind,
    }
}

/// Whether a periodic driver event lists any track that is playing --
/// queue tracks and tracks mixed beside the queue alike.
#[must_use]
pub fn any_track_playing(ctx: &EventContext<'_>) -> bool {
    let EventContext::Track(tracks) = ctx else {
        return false;
    };
    tracks
        .iter()
        .any(|(state, _)| matches!(state.playing, PlayMode::Play))
}

/// Hears every track that ends on a call.
#[async_trait]
pub trait QueueListener: Send + Sync + 'static {
    /// Every track in one songbird `End` event, in songbird's order.
    async fn tracks_ended(&self, ended: &[TrackEnded]);
}

struct QueueAdapter<L>(L);

#[async_trait]
impl<L: QueueListener> EventHandler for QueueAdapter<L> {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::Track(tracks) = ctx else {
            return None;
        };
        let mut ended = Vec::with_capacity(tracks.len());
        for (state, handle) in *tracks {
            ended.push(TrackEnded {
                entry: entry_of(handle).await,
                ending: ending_of(state),
            });
        }
        self.0.tracks_ended(&ended).await;
        None
    }
}

/// Register `listener` for every track end on `call`, guarded against its panics.
pub fn watch_queue(call: &mut Call, listener: impl QueueListener) {
    add_guarded_global(call, Event::Track(TrackEvent::End), QueueAdapter(listener));
}

/// Hears the moments of one track it armed itself for.
#[async_trait]
pub trait TrackListener: Send + Sync + 'static {
    async fn signal(&self, signal: &TrackSignal) -> Watch;
}

struct TrackAdapter {
    kind: SignalKind,
    listener: Arc<dyn TrackListener>,
}

#[async_trait]
impl EventHandler for TrackAdapter {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::Track(tracks) = ctx else {
            return None;
        };
        let (state, _) = tracks.first()?;
        let signal = match self.kind {
            SignalKind::Playable => TrackSignal::Playable,
            SignalKind::Errored => TrackSignal::Errored(ending_of(state)),
            SignalKind::Ended => TrackSignal::Ended(ending_of(state)),
        };
        match self.listener.signal(&signal).await {
            Watch::Keep => None,
            Watch::Cancel => Some(Event::Cancel),
        }
    }
}

/// A track that is playing or queued, as far as anything outside this module
/// may touch it.
#[derive(Clone)]
pub struct PlayingTrack(TrackHandle);

impl PlayingTrack {
    pub(crate) fn new(handle: TrackHandle) -> Self {
        Self(handle)
    }

    #[must_use]
    pub fn id(&self) -> uuid::Uuid {
        self.0.uuid()
    }

    /// Arm `listener` for each of `on`, guarded.
    ///
    /// [`Watch::Cancel`] is answered to songbird with `Event::Cancel` for the
    /// signal kind just delivered, and for no other kind of the listener's. That
    /// is what the adapter returns; whether songbird then drops the handler is
    /// its own business (its untimed track events appear to keep it), so a
    /// listener must not rely on a `Cancel` to stop hearing signals. Kinds are
    /// armed one by one, so an `Err(TrackGone)` may leave earlier kinds armed on
    /// a track that has ended.
    ///
    /// # Errors
    /// The track has already ended.
    #[expect(
        clippy::disallowed_methods,
        reason = "the guard: the handler is registered wrapped in Guarded"
    )]
    pub fn watch(
        &self,
        on: &[SignalKind],
        listener: Arc<dyn TrackListener>,
    ) -> Result<(), TrackGone> {
        for &kind in on {
            let event = Event::Track(match kind {
                SignalKind::Playable => TrackEvent::Playable,
                SignalKind::Errored => TrackEvent::Error,
                SignalKind::Ended => TrackEvent::End,
            });
            let adapter = TrackAdapter {
                kind,
                listener: listener.clone(),
            };
            self.0
                .add_event(event, Guarded(adapter))
                .map_err(|e| TrackGone(e.to_string()))?;
        }
        Ok(())
    }

    /// songbird's seek, awaited with no timeout (as /gp and themes do today).
    ///
    /// # Errors
    /// The track is gone, or the seek failed.
    pub async fn seek(&self, to: Duration) -> Result<(), TrackGone> {
        self.0
            .seek(to)
            .result_async()
            .await
            .map(|_| ())
            .map_err(|e| TrackGone(e.to_string()))
    }

    /// Stop the track. Audited nowhere, as today.
    ///
    /// # Errors
    /// The track has already ended.
    #[expect(
        clippy::disallowed_methods,
        reason = "unaudited by design, as every caller of this is today: a theme or clip, not a queue skip"
    )]
    pub fn stop(&self) -> Result<(), TrackGone> {
        self.0.stop().map_err(|e| TrackGone(e.to_string()))
    }
}

/// Seek the current track, bounded by [`SEEK_TIMEOUT`]. `id` must still be
/// current, else [`SeekOutcome::Failed`]. The call lock is not held while
/// waiting on the driver.
pub async fn seek_current(call: &Arc<Mutex<Call>>, id: uuid::Uuid, to: Duration) -> SeekOutcome {
    let current = songbird_queue(&*call.lock().await).current();
    let Some(current) = current.filter(|t| t.uuid() == id) else {
        return SeekOutcome::Failed;
    };
    match tokio::time::timeout(SEEK_TIMEOUT, current.seek(to).result_async()).await {
        Ok(Ok(_)) => SeekOutcome::Done,
        Ok(Err(e)) => {
            tracing::warn!("seek: the driver refused: {e}");
            SeekOutcome::Failed
        },
        Err(_) => SeekOutcome::TimedOut,
    }
}

/// Set the current track's volume; a track that has just ended is not an error.
pub async fn set_current_volume(call: &Arc<Mutex<Call>>, volume: f32) {
    let current = songbird_queue(&*call.lock().await).current();
    if let Some(track) = current {
        if let Err(e) = track.set_volume(volume) {
            tracing::debug!("could not set the track volume: {e}");
        }
    }
}

/// The panic guard, for crack-core's non-track handlers.
pub fn add_guarded_global<H: EventHandler + 'static>(call: &mut Call, event: Event, handler: H) {
    #[expect(
        clippy::disallowed_methods,
        reason = "the guard: this is the one place a global handler is registered"
    )]
    call.add_global_event(event, Guarded(handler));
}

/// A songbird [`EventHandler`] whose panics are logged and swallowed instead of
/// taking the call's event task down.
///
/// 🔑 songbird runs every handler's `act` inline, on the call's one event task,
/// and that task keeps the call's global handlers, every track's event store and
/// every track's state as plain locals (`driver/tasks/events.rs`). A panic in
/// any handler unwinds the task and drops all of it: the queue stops advancing,
/// because its own `End` handler is gone; autoplay, idle-disconnect and the
/// queue-message refresh go quiet; and nothing but the panic is ever logged.
/// v0.12.0's autoplay did exactly that on TuneTitan. `clippy.toml` bans
/// songbird's own registration methods everywhere else.
pub struct Guarded<H>(pub H);

#[async_trait]
impl<H: EventHandler> EventHandler for Guarded<H> {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        match AssertUnwindSafe(self.0.act(ctx)).catch_unwind().await {
            Ok(next) => next,
            Err(panic) => {
                tracing::error!(
                    "songbird event handler {} panicked; the call's event task survives: {}",
                    std::any::type_name::<H>(),
                    panic_message(panic.as_ref())
                );
                None
            },
        }
    }
}

/// The text of a panic, from either payload `panic!` produces.
fn panic_message(panic: &(dyn Any + Send)) -> &str {
    if let Some(message) = panic.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message
    } else {
        "a panic with no message"
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::ops::test_support::{titled, GUILD};
    use crate::music::{
        ops::test_support::{offline_call, standalone_call},
        queue::{enqueue, new_track},
    };
    use serenity::all::UserId;
    use std::time::Duration;

    fn source() -> songbird::input::Input {
        songbird::input::File::new("/nonexistent/x.mp3").into()
    }

    #[tokio::test]
    async fn a_view_lists_tracks_in_play_order_with_who_asked() {
        let call = offline_call();
        let (a, b) = {
            let mut handler = call.lock().await;
            let a = enqueue(
                &mut handler,
                new_track(source(), Some(titled("a")), Some(UserId::new(42))),
                None,
            );
            let b = enqueue(
                &mut handler,
                new_track(source(), Some(titled("b")), None),
                None,
            );
            (a, b)
        };
        let view = queue_view(&call).await;
        assert_eq!(view.entries.len(), 2);
        assert_eq!(view.entries[0].title(), Some("a"));
        assert_eq!(view.entries[1].title(), Some("b"));
        assert_eq!(
            view.entries[0].requester,
            Some(Requester::User(UserId::new(42)))
        );
        assert_eq!(view.entries[1].requester, Some(Requester::Auto));
        assert_eq!(view.current().unwrap().id, a.uuid());
        assert_eq!(view.upcoming()[0].id, b.uuid());
        assert_eq!(queue_len(&call).await, 2);
        assert_eq!(current_entry(&call).await.unwrap().id, a.uuid());
    }

    #[tokio::test]
    async fn an_entry_without_metadata_has_none() {
        let call = offline_call();
        enqueue(
            &mut *call.lock().await,
            new_track(source(), None, None),
            None,
        );
        let view = queue_view(&call).await;
        assert!(view.entries[0].meta.is_none());
        assert_eq!(view.entries[0].title(), None);
    }

    #[tokio::test]
    async fn an_empty_call_views_empty() {
        let call = offline_call();
        let view = queue_view(&call).await;
        assert!(view.is_empty());
        assert!(current_entry(&call).await.is_none());
        assert_eq!(queue_len(&call).await, 0);
        assert!(playback(&call).await.is_none());
    }

    #[tokio::test]
    async fn playback_of_a_stalled_driver_is_none() {
        // An offline Call::standalone never answers get_info; the outer guard
        // fails the test instead of hanging it if the bound is missing.
        let call = Arc::new(Mutex::new(standalone_call(GUILD, UserId::new(2))));
        enqueue(
            &mut *call.lock().await,
            new_track(source(), None, None),
            None,
        );
        let got = tokio::time::timeout(TRACK_INFO_TIMEOUT * 2, playback(&call))
            .await
            .expect("playback outlived TRACK_INFO_TIMEOUT");
        assert!(got.is_none() || got == Some(playback_of(&TrackState::default())));
    }

    #[test]
    fn playback_reads_pause_and_infinite_loop() {
        let state = TrackState {
            playing: PlayMode::Pause,
            loops: LoopState::Infinite,
            position: Duration::from_secs(61),
            ..TrackState::default()
        };
        assert_eq!(
            playback_of(&state),
            Playback {
                position: Duration::from_secs(61),
                play_time: Duration::ZERO,
                playing: false,
                paused: true,
                looping: true,
            }
        );
    }

    #[test]
    fn playback_reads_play_as_playing() {
        let got = playback_of(&state(PlayMode::Play));
        assert!(got.playing && !got.paused && !got.looping);
        assert_eq!(got.position, Duration::from_secs(3));
        assert_eq!(got.play_time, Duration::from_secs(4));
    }

    #[test]
    fn a_stopped_ended_or_errored_track_is_neither_playing_nor_paused() {
        for mode in [
            PlayMode::Stop,
            PlayMode::End,
            PlayMode::Errored(parse_failure()),
        ] {
            let got = playback_of(&state(mode));
            assert!(!got.playing && !got.paused);
        }
    }

    /// `Playback::looping` means looping forever: a finite repeat count is not it.
    /// (The bot only ever sets `Infinite` or `Finite(0)`.)
    #[test]
    fn a_finite_loop_count_is_not_looping() {
        use serenity::nonmax::NonMaxU32;
        for n in [0, 3] {
            let loops = LoopState::Finite(NonMaxU32::new(n).unwrap());
            let st = TrackState {
                loops,
                ..TrackState::default()
            };
            assert!(!playback_of(&st).looping);
        }
    }

    #[tokio::test]
    async fn the_sync_readers_count_a_locked_call() {
        let call = offline_call();
        {
            let handler = call.lock().await;
            assert_eq!(queued(&handler), 0);
            assert!(!has_current(&handler));
        }
        for _ in 0..2 {
            enqueue(
                &mut *call.lock().await,
                new_track(source(), None, None),
                None,
            );
        }
        let handler = call.lock().await;
        assert_eq!(queued(&handler), 2);
        assert!(has_current(&handler));
    }

    #[tokio::test]
    async fn the_combined_readers_agree_with_the_queue() {
        let call = offline_call();
        let (view, info) = view_and_playback(&call).await;
        assert!(view.is_empty() && info.is_none());
        assert!(current_and_playback(&call).await.is_none());

        let a = enqueue(
            &mut *call.lock().await,
            new_track(source(), Some(titled("a")), None),
            None,
        );
        let b = enqueue(
            &mut *call.lock().await,
            new_track(source(), Some(titled("b")), None),
            None,
        );
        let (view, _) = view_and_playback(&call).await;
        assert_eq!(
            view.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![a.uuid(), b.uuid()]
        );
        let (entry, _) = current_and_playback(&call).await.unwrap();
        assert_eq!(entry.id, a.uuid());
    }

    /// A track that is no longer current is never answered with its
    /// successor's state.
    #[tokio::test]
    async fn the_playback_of_an_entry_is_none_once_it_is_not_current() {
        let call = offline_call();
        enqueue(
            &mut *call.lock().await,
            new_track(source(), None, None),
            None,
        );
        assert!(playback_of_entry(&call, uuid::Uuid::new_v4())
            .await
            .is_none());
    }

    // ---- the panic guard ----

    struct Panics;

    #[async_trait]
    impl EventHandler for Panics {
        async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
            panic!("TrackHandle::data generic does not match type set in TrackHandle::set_data")
        }
    }

    struct Cancels;

    #[async_trait]
    impl EventHandler for Cancels {
        async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
            Some(Event::Cancel)
        }
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_none_instead_of_unwinding() {
        assert!(Guarded(Panics)
            .act(&EventContext::Track(&[]))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_handler_that_returns_is_passed_straight_through() {
        assert!(matches!(
            Guarded(Cancels).act(&EventContext::Track(&[])).await,
            Some(Event::Cancel)
        ));
    }

    struct Counts(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait]
    impl EventHandler for Counts {
        async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None
        }
    }

    /// Runs a real, unconnected songbird call with a handler that panics on
    /// every tick beside one that counts ticks, and reports whether the counter
    /// was still counting after the first panics.
    // The unguarded case registers through songbird directly: showing what
    // `add_guarded_global` prevents is the point of it.
    #[allow(clippy::disallowed_methods)]
    async fn counter_survives(guard_the_panic: bool) -> bool {
        use std::sync::atomic::Ordering;

        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut call = standalone_call(GUILD, UserId::new(2));
        let every_tick = || Event::Periodic(Duration::from_millis(20), None);
        if guard_the_panic {
            add_guarded_global(&mut call, every_tick(), Panics);
        } else {
            call.add_global_event(every_tick(), Panics);
        }
        add_guarded_global(&mut call, every_tick(), Counts(ticks.clone()));

        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = ticks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = ticks.load(Ordering::SeqCst);
        drop(call);
        after > before
    }

    /// The premise, pinned against songbird itself: one unguarded panic stops
    /// every other handler on the call. If songbird ever isolates handlers,
    /// this fails and the guard can go.
    #[tokio::test]
    async fn an_unguarded_panic_stops_the_calls_other_handlers() {
        assert!(!counter_survives(false).await);
    }

    #[tokio::test]
    async fn a_guarded_panic_leaves_the_calls_other_handlers_running() {
        assert!(counter_survives(true).await);
    }

    #[test]
    fn a_panic_message_is_read_from_either_payload() {
        let literal: Box<dyn Any + Send> = Box::new("literal");
        let formatted: Box<dyn Any + Send> = Box::new(String::from("formatted"));
        let neither: Box<dyn Any + Send> = Box::new(7_u8);

        assert_eq!(panic_message(literal.as_ref()), "literal");
        assert_eq!(panic_message(formatted.as_ref()), "formatted");
        assert_eq!(panic_message(neither.as_ref()), "a panic with no message");
    }

    // ---- endings, queue listener, track listener ----

    fn state(playing: PlayMode) -> TrackState {
        TrackState {
            playing,
            position: Duration::from_secs(3),
            play_time: Duration::from_secs(4),
            ..TrackState::default()
        }
    }

    #[test]
    fn an_ending_maps_songbird_modes() {
        use songbird::tracks::PlayError;
        use symphonia::core::errors::Error as SymphoniaError;

        let end = ending_of(&state(PlayMode::End));
        assert_eq!(end.kind, EndKind::Finished);
        assert_eq!(end.play_time, Duration::from_secs(4));
        assert_eq!(end.position, Duration::from_secs(3));
        assert_eq!(ending_of(&state(PlayMode::Stop)).kind, EndKind::Stopped);
        let err = PlayError::Parse(Arc::new(SymphoniaError::Unsupported("nope")));
        let text = err.to_string();
        assert_eq!(
            ending_of(&state(PlayMode::Errored(err))).kind,
            EndKind::Failed {
                reason: FailReason::Format,
                error: text
            }
        );
        assert_eq!(ending_of(&state(PlayMode::Play)).kind, EndKind::Finished);
    }

    // 🪤 songbird plays nothing on an unconnected `Call` (its mixer only runs
    // with a voice connection, and the test-only config that skips one is not
    // public), so no track ever starts or ends here. The adapters are driven
    // through `act` with the context songbird would build; what songbird does
    // with a registration is songbird's own tested business.

    /// A track on an offline call, and the call (a track lives only as long as
    /// its call).
    async fn offline_track(title: &str, requester: u64) -> (Arc<Mutex<Call>>, TrackHandle) {
        let call = offline_call();
        let handle = enqueue(&mut *call.lock().await, boom(title, requester), None);
        (call, handle)
    }

    fn boom(title: &str, requester: u64) -> crate::music::queue::QueuedTrack {
        new_track(source(), Some(titled(title)), Some(UserId::new(requester)))
    }

    fn parse_failure() -> songbird::tracks::PlayError {
        use symphonia::core::errors::Error as SymphoniaError;
        songbird::tracks::PlayError::Parse(Arc::new(SymphoniaError::Unsupported("nope")))
    }

    struct Sends(tokio::sync::mpsc::UnboundedSender<Vec<TrackEnded>>);

    #[async_trait]
    impl QueueListener for Sends {
        async fn tracks_ended(&self, ended: &[TrackEnded]) {
            let _ = self.0.send(ended.to_vec());
        }
    }

    #[tokio::test]
    async fn the_queue_listener_hears_a_track_end_with_its_entry() {
        let (_call, a) = offline_track("boom", 7).await;
        let (_call_b, b) = offline_track("fine", 1).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let failed = state(PlayMode::Errored(parse_failure()));
        let finished = state(PlayMode::End);
        let tracks = [(&failed, &a), (&finished, &b)];

        let next = QueueAdapter(Sends(tx))
            .act(&EventContext::Track(&tracks))
            .await;

        assert!(next.is_none());
        let ended = rx.recv().await.unwrap();
        assert_eq!(ended.len(), 2, "one event, every track in it, in order");
        assert_eq!(ended[0].entry.id, a.uuid());
        assert_eq!(ended[0].entry.title(), Some("boom"));
        assert_eq!(
            ended[0].entry.requester,
            Some(Requester::User(UserId::new(7)))
        );
        assert!(matches!(ended[0].ending.kind, EndKind::Failed { .. }));
        assert_eq!(ended[1].entry.title(), Some("fine"));
        assert_eq!(ended[1].entry.requester, Some(Requester::Auto));
        assert_eq!(ended[1].ending.kind, EndKind::Finished);
    }

    struct PanicsOnce(
        std::sync::atomic::AtomicUsize,
        Arc<std::sync::atomic::AtomicUsize>,
    );

    #[async_trait]
    impl QueueListener for PanicsOnce {
        async fn tracks_ended(&self, _ended: &[TrackEnded]) {
            use std::sync::atomic::Ordering;
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("first one");
            }
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_panicking_queue_listener_does_not_stop_the_next_event() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_call, handle) = offline_track("a", 1).await;
        let counted = Arc::new(AtomicUsize::new(0));
        // Registered the way `watch_queue` registers it: behind the guard.
        let guarded = Guarded(QueueAdapter(PanicsOnce(
            AtomicUsize::new(0),
            counted.clone(),
        )));
        let ended = state(PlayMode::End);
        let tracks = [(&ended, &handle)];
        let ctx = EventContext::Track(&tracks);

        assert!(guarded.act(&ctx).await.is_none(), "the panic is swallowed");
        assert_eq!(counted.load(Ordering::SeqCst), 0);
        assert!(guarded.act(&ctx).await.is_none());
        assert_eq!(counted.load(Ordering::SeqCst), 1, "the next event is heard");
    }

    #[tokio::test]
    async fn watch_queue_registers_on_a_call() {
        let call = offline_call();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        watch_queue(&mut *call.lock().await, Sends(tx));
    }

    struct Records {
        seen: std::sync::Mutex<Vec<TrackSignal>>,
        answer: Watch,
    }

    #[async_trait]
    impl TrackListener for Records {
        async fn signal(&self, signal: &TrackSignal) -> Watch {
            self.seen.lock().unwrap().push(signal.clone());
            self.answer
        }
    }

    fn records(answer: Watch) -> Arc<Records> {
        Arc::new(Records {
            seen: std::sync::Mutex::default(),
            answer,
        })
    }

    /// What a listener armed for `kind` is told when songbird reports `playing`.
    async fn told(kind: SignalKind, playing: PlayMode) -> Vec<TrackSignal> {
        let (_call, handle) = offline_track("x", 1).await;
        let l = records(Watch::Keep);
        let adapter = TrackAdapter {
            kind,
            listener: l.clone(),
        };
        let st = state(playing);
        adapter.act(&EventContext::Track(&[(&st, &handle)])).await;
        let seen = l.seen.lock().unwrap().clone();
        seen
    }

    #[tokio::test]
    async fn any_track_playing_reads_the_event_list() {
        let (_call, handle) = offline_track("x", 1).await;
        let (play, pause, stop) = (
            state(PlayMode::Play),
            state(PlayMode::Pause),
            state(PlayMode::Stop),
        );
        assert!(any_track_playing(&EventContext::Track(&[
            (&pause, &handle),
            (&play, &handle)
        ])));
        assert!(!any_track_playing(&EventContext::Track(&[
            (&pause, &handle),
            (&stop, &handle)
        ])));
        assert!(!any_track_playing(&EventContext::Track(&[])));
        assert!(!any_track_playing(&EventContext::ClientDisconnect(
            songbird::model::payload::ClientDisconnect {
                user_id: songbird::model::id::UserId(1)
            }
        )));
    }

    #[tokio::test]
    async fn the_adapter_builds_the_signal_of_the_kind_it_was_armed_for() {
        assert_eq!(
            told(SignalKind::Playable, PlayMode::Play).await,
            vec![TrackSignal::Playable]
        );
        let ended = told(SignalKind::Ended, PlayMode::Stop).await;
        assert_eq!(
            ended,
            vec![TrackSignal::Ended(ending_of(&state(PlayMode::Stop)))]
        );
        let errored = told(SignalKind::Errored, PlayMode::Errored(parse_failure())).await;
        assert!(matches!(
            errored.as_slice(),
            [TrackSignal::Errored(Ending {
                kind: EndKind::Failed {
                    reason: FailReason::Format,
                    ..
                },
                ..
            })]
        ));
    }

    #[tokio::test]
    async fn watch_cancel_is_answered_with_event_cancel() {
        let (_call, handle) = offline_track("x", 1).await;
        let st = state(PlayMode::End);
        for (answer, expected) in [(Watch::Keep, None), (Watch::Cancel, Some(()))] {
            let adapter = TrackAdapter {
                kind: SignalKind::Ended,
                listener: records(answer),
            };
            let next = adapter.act(&EventContext::Track(&[(&st, &handle)])).await;
            assert_eq!(matches!(next, Some(Event::Cancel)).then_some(()), expected);
        }
    }

    #[tokio::test]
    async fn watching_a_live_track_arms_it() {
        let (_call, handle) = offline_track("x", 1).await;
        let track = PlayingTrack::new(handle);
        assert_eq!(
            track.watch(
                &[SignalKind::Ended, SignalKind::Errored],
                records(Watch::Keep)
            ),
            Ok(())
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test: stop is the way to see whether the track is gone"
    )]
    #[tokio::test]
    async fn watching_an_ended_track_is_track_gone() {
        let (call, handle) = offline_track("x", 1).await;
        let track = PlayingTrack::new(handle);
        let l = records(Watch::Keep);
        // A track ends with its driver: dropping the call is the one way to end
        // one offline. The driver takes a moment to wind down.
        drop(call);
        let mut gone = false;
        for _ in 0..100 {
            if track.stop().is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "stop() never reported the track gone");
        assert!(matches!(
            track.watch(&[SignalKind::Ended], l),
            Err(TrackGone(_))
        ));
        assert!(matches!(
            track.seek(Duration::from_secs(1)).await,
            Err(TrackGone(_))
        ));
    }

    #[tokio::test]
    async fn seek_current_refuses_an_id_that_is_not_current() {
        let call = offline_call();
        assert_eq!(
            seek_current(&call, uuid::Uuid::new_v4(), Duration::from_secs(5)).await,
            SeekOutcome::Failed
        );
        enqueue(&mut *call.lock().await, boom("x", 1), None);
        assert_eq!(
            seek_current(&call, uuid::Uuid::new_v4(), Duration::from_secs(5)).await,
            SeekOutcome::Failed
        );
    }
}
