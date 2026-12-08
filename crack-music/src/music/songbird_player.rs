#![cfg_attr(
    not(test),
    expect(dead_code, reason = "used from Task 4, when the bot switches over")
)]
#![expect(
    clippy::disallowed_types,
    reason = "the songbird player: the one module that drives songbird tracks"
)]
//! The one real [`Player`]: it drives a songbird `Call`, holding at most one
//! playing track and one prepared (paused) next track, and readies the
//! prepared one shortly before the current one ends, as songbird's own queue
//! does (`SongPreloader`).
//!
//! 🔑 No lock here is held across an `.await`. The slots are a `std` mutex
//! shared with the track event handlers; the `Call` is locked only around
//! `Driver::play` and `current_channel`.

use crate::music::{
    ops::TRACK_INFO_TIMEOUT,
    player::{PlayLink, PlayRequest, Player, PlayerEvent, PlayerFactory, Progress, Warm},
    playing::{ending_of, Guarded},
    view::{EndKind, Ending, TrackGone},
};
use crack_common::{errors::CrackedError, failure::FailReason};
use crack_types::ytdl_for_url;
use serenity::{
    all::{ChannelId, GuildId},
    async_trait,
};
use songbird::{
    events::EventData,
    input::{HttpRequest, Input, YoutubeDl},
    tracks::{Track, TrackHandle},
    Call, Event, EventContext, EventHandler, Songbird, TrackEvent,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};
use tokio::sync::{mpsc::UnboundedSender, Mutex as AsyncMutex};
use uuid::Uuid;

/// The songbird input for a link: `Url` through `ytdl_for_url` then
/// `with_proxy_fallback`; `Direct` through `HttpRequest`; `Search` through
/// `YoutubeDl::new_search`.
///
/// The refused-stream retry is not applied here: [`SongbirdPlayer`] applies it
/// once to whatever input it builds a track from, a warm one included.
///
/// # Errors
/// A link yt-dlp must not be given (not an http(s) URL).
pub(crate) fn input_for(link: &PlayLink, http: &reqwest::Client) -> Result<Input, CrackedError> {
    Ok(match link {
        PlayLink::Url(url) => crate::sources::proxy_fallback::with_proxy_fallback(
            ytdl_for_url(http.clone(), url)?.into(),
            url.clone(),
        ),
        PlayLink::Direct(url) => HttpRequest::new(http.clone(), url.clone()).into(),
        // 🔒 `new_search`, never `new`: its `ytsearch1:` prefix keeps search
        // text starting with `-` from being read as a yt-dlp option.
        PlayLink::Search(text) => YoutubeDl::new_search(http.clone(), text.clone()).into(),
    })
}

/// A warm input for `PlaySource::warmed`.
#[must_use]
pub fn warm_input(input: Input) -> Warm {
    Warm::new(input)
}

enum Source {
    Guild(Arc<Songbird>, GuildId),
    Call(Arc<AsyncMutex<Call>>),
}

#[derive(Default)]
struct Slots {
    current: Option<(Uuid, TrackHandle)>,
    prepared: Option<(Uuid, TrackHandle)>,
    /// The `played` flag of the track in `current`, and in `prepared`.
    current_played: Option<Played>,
    prepared_played: Option<Played>,
    mark_passed: bool,
}

/// Per track, shared with its event handlers: set once the track has been
/// made `current`. Songbird reports a track's `End` some time after `stop`,
/// by when the next track may already be current, so a track's report cannot
/// depend on the slot: it depends on this flag, which belongs to the track
/// (not its id, so a stale `End` of a discarded track cannot end a later one).
type Played = Arc<Flags>;

#[derive(Default)]
struct Flags {
    played: AtomicBool,
    /// Songbird has said the track is ready, reported or not: a prepared
    /// track is readied before it plays, and its `Playable` is held back
    /// until `play` promotes it.
    playable: AtomicBool,
}

type SharedSlots = Arc<Mutex<Slots>>;

fn lock(slots: &Mutex<Slots>) -> MutexGuard<'_, Slots> {
    slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct SongbirdPlayer {
    source: Source,
    http: reqwest::Client,
    events: UnboundedSender<PlayerEvent>,
    slots: SharedSlots,
    /// Tracks handed to the call.
    #[cfg(test)]
    handed: std::sync::atomic::AtomicUsize,
    /// Ids passed to `halt`.
    #[cfg(test)]
    halted: Mutex<Vec<Uuid>>,
}

impl SongbirdPlayer {
    /// Drives whatever `Call` songbird has registered for `guild` at each command.
    #[must_use]
    pub fn for_guild(
        songbird: Arc<Songbird>,
        guild: GuildId,
        http: reqwest::Client,
        events: UnboundedSender<PlayerEvent>,
    ) -> Arc<Self> {
        Self::new(Source::Guild(songbird, guild), http, events)
    }

    /// Drives this one call: tests.
    #[must_use]
    pub fn on_call(
        call: Arc<AsyncMutex<Call>>,
        http: reqwest::Client,
        events: UnboundedSender<PlayerEvent>,
    ) -> Arc<Self> {
        Self::new(Source::Call(call), http, events)
    }

    /// The factory `Queues::new` takes in production.
    #[must_use]
    pub fn factory(songbird: Arc<Songbird>, http: reqwest::Client) -> PlayerFactory {
        Arc::new(move |guild, events| {
            Self::for_guild(songbird.clone(), guild, http.clone(), events) as Arc<dyn Player>
        })
    }

    fn new(
        source: Source,
        http: reqwest::Client,
        events: UnboundedSender<PlayerEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            http,
            events,
            slots: Arc::default(),
            #[cfg(test)]
            handed: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            halted: Mutex::default(),
        })
    }

    #[cfg(test)]
    fn tracks_handed_to_the_call(&self) -> usize {
        self.handed.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "this player owns the call: asking whether one is registered is its question, and a missing one is reported as a failed play; it is not a connection test"
    )]
    fn call(&self) -> Option<Arc<AsyncMutex<Call>>> {
        match &self.source {
            Source::Guild(songbird, guild) => songbird.get(*guild),
            Source::Call(call) => Some(call.clone()),
        }
    }

    fn send(&self, event: PlayerEvent) {
        // A dropped receiver means the queue is gone; nothing to tell.
        let _ = self.events.send(event);
    }

    fn fail_to_open(&self, id: Uuid, error: String) {
        tracing::warn!(%id, %error, "the songbird player cannot start a track");
        self.send(PlayerEvent::Ended(
            id,
            Ending {
                play_time: Duration::ZERO,
                position: Duration::ZERO,
                kind: EndKind::Failed {
                    reason: FailReason::Open,
                    error,
                },
            },
        ));
    }

    /// The paused track for `req`, its events attached, not yet handed to the call.
    #[expect(
        clippy::disallowed_methods,
        reason = "the songbird player is the one place a Track is built and armed: it attaches the end, error, playable and preload handlers itself, each Guarded"
    )]
    fn build(&self, req: PlayRequest) -> Result<(Track, Played), CrackedError> {
        let PlayRequest {
            id,
            link,
            warm,
            volume,
            preload_at,
        } = req;
        let warm_input = warm.and_then(|warm| match warm.take::<Input>() {
            Ok(input) => Some(input),
            Err(_) => {
                tracing::warn!(%id, "a warm input that is not a songbird Input; using the link");
                None
            },
        });
        let input = match warm_input {
            Some(input) => input,
            None => input_for(&link, &self.http)?,
        };
        let mut track = Track::new_with_uuid(crate::sources::retry::retry_refused(input), id);
        if let Some(volume) = volume {
            track = track.volume(volume);
        }
        let track = track.pause();
        let mut track = track;
        let end = Event::Track(TrackEvent::End);
        let error = Event::Track(TrackEvent::Error);
        let playable = Event::Track(TrackEvent::Playable);
        let slots = &self.slots;
        let played = Played::default();
        track.events.add_event(
            EventData::new(
                end,
                Guarded(EndHandler {
                    played: played.clone(),
                    slots: slots.clone(),
                    events: self.events.clone(),
                }),
            ),
            Duration::ZERO,
        );
        track.events.add_event(
            EventData::new(
                error,
                Guarded(ErrorHandler {
                    played: played.clone(),
                    events: self.events.clone(),
                }),
            ),
            Duration::ZERO,
        );
        track.events.add_event(
            EventData::new(
                playable,
                Guarded(PlayableHandler {
                    played: played.clone(),
                    events: self.events.clone(),
                }),
            ),
            Duration::ZERO,
        );
        if let Some(at) = preload_at {
            track.events.add_event(
                EventData::new(
                    Event::Delayed(at),
                    Guarded(PreloadMark {
                        id,
                        slots: slots.clone(),
                    }),
                ),
                Duration::ZERO,
            );
        }
        Ok((track, played))
    }

    /// Hand a built track to the call. It stays paused.
    #[expect(
        clippy::disallowed_methods,
        reason = "the songbird player is the one place a track is handed to the driver, as songbird's own queue does"
    )]
    async fn hand_over(&self, track: Track) -> Option<TrackHandle> {
        let call = self.call()?;
        #[cfg(test)]
        self.handed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let handle = call.lock().await.play(track);
        Some(handle)
    }

    async fn build_and_hand_over(&self, req: PlayRequest) -> Result<(TrackHandle, Played), String> {
        let (track, played) = self.build(req).map_err(|e| e.to_string())?;
        let handle = self
            .hand_over(track)
            .await
            .ok_or_else(|| "no voice call is registered".to_owned())?;
        Ok((handle, played))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the songbird player starts the tracks it was told to play; the queue audits the skip or resume that asked"
    )]
    fn start(handle: &TrackHandle) -> bool {
        handle.play().is_ok()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the songbird player stops the tracks it was told to stop; the queue audits the skip that asked"
    )]
    fn halt(&self, id: Uuid, handle: &TrackHandle) {
        #[cfg(test)]
        lock_any(&self.halted).push(id);
        if handle.stop().is_err() {
            tracing::debug!(%id, "stopping a track that has already ended");
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the songbird player pauses the track it was told to pause; the queue audits the pause that asked"
    )]
    fn hold(handle: &TrackHandle) -> bool {
        handle.pause().is_ok()
    }

    fn current_handle(&self) -> Option<TrackHandle> {
        lock(&self.slots).current.as_ref().map(|(_, h)| h.clone())
    }

    fn handle_of(&self, id: Uuid) -> Option<TrackHandle> {
        let slots = lock(&self.slots);
        slots
            .current
            .iter()
            .chain(slots.prepared.iter())
            .find(|(held, _)| *held == id)
            .map(|(_, h)| h.clone())
    }
}

#[cfg(test)]
fn lock_any<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `End`: tell the queue, if the track was ever made current, and free
/// whichever slot still holds this very track. A prepared track that was
/// forgotten or replaced before it played reports nothing.
struct EndHandler {
    played: Played,
    slots: SharedSlots,
    events: UnboundedSender<PlayerEvent>,
}

#[async_trait]
impl EventHandler for EndHandler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::Track(tracks) = ctx else {
            return None;
        };
        let (state, handle) = tracks.first()?;
        let id = handle.uuid();
        {
            let mut slots = lock(&self.slots);
            if slots
                .current_played
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, &self.played))
            {
                slots.current = None;
                slots.current_played = None;
            }
            if slots
                .prepared_played
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, &self.played))
            {
                slots.prepared = None;
                slots.prepared_played = None;
            }
        }
        if self.played.played.load(Ordering::SeqCst) {
            let _ = self.events.send(PlayerEvent::Ended(id, ending_of(state)));
        }
        None
    }
}

struct ErrorHandler {
    played: Played,
    events: UnboundedSender<PlayerEvent>,
}

#[async_trait]
impl EventHandler for ErrorHandler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::Track(tracks) = ctx else {
            return None;
        };
        let (state, handle) = tracks.first()?;
        if self.played.played.load(Ordering::SeqCst) {
            let _ = self
                .events
                .send(PlayerEvent::Errored(handle.uuid(), ending_of(state)));
        }
        None
    }
}

struct PlayableHandler {
    played: Played,
    events: UnboundedSender<PlayerEvent>,
}

#[async_trait]
impl EventHandler for PlayableHandler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::Track(tracks) = ctx else {
            return None;
        };
        let (_, handle) = tracks.first()?;
        self.played.playable.store(true, Ordering::SeqCst);
        if self.played.played.load(Ordering::SeqCst) {
            let _ = self.events.send(PlayerEvent::Playable(handle.uuid()));
        }
        None
    }
}

/// The preload mark of track `id`: if it is still current, ready the prepared
/// track now and remember the mark has passed (as songbird's `SongPreloader`).
struct PreloadMark {
    id: Uuid,
    slots: SharedSlots,
}

#[async_trait]
impl EventHandler for PreloadMark {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        let mut slots = lock(&self.slots);
        if slots
            .current
            .as_ref()
            .is_some_and(|(held, _)| *held == self.id)
        {
            slots.mark_passed = true;
            if let Some((_, prepared)) = &slots.prepared {
                // The sync form: fire and ignore, as songbird's queue does.
                drop(prepared.make_playable());
            }
        }
        None
    }
}

#[async_trait]
impl Player for SongbirdPlayer {
    async fn play(&self, req: PlayRequest) {
        let id = req.id;
        let volume = req.volume;
        let mut announce_playable = false;
        let promoted = {
            let mut slots = lock(&self.slots);
            if slots.prepared.as_ref().is_some_and(|(held, _)| *held == id) {
                let prepared = slots.prepared.take();
                slots.current.clone_from(&prepared);
                slots.current_played = slots.prepared_played.take();
                if let Some(played) = &slots.current_played {
                    played.played.store(true, Ordering::SeqCst);
                    announce_playable = played.playable.load(Ordering::SeqCst);
                }
                slots.mark_passed = false;
                prepared.map(|(_, h)| h)
            } else {
                None
            }
        };
        if let Some(handle) = promoted {
            if let Some(volume) = volume {
                let _ = handle.set_volume(volume);
            }
            if announce_playable {
                self.send(PlayerEvent::Playable(id));
            }
            if Self::start(&handle) {
                return;
            }
            // The prepared track died before its turn (it failed to open).
            tracing::debug!(%id, "the prepared track is gone; building it again");
            let mut slots = lock(&self.slots);
            if slots.current.as_ref().is_some_and(|(held, _)| *held == id) {
                slots.current = None;
                slots.current_played = None;
            }
        }
        match self.build_and_hand_over(req).await {
            Ok((handle, played)) => {
                {
                    let mut slots = lock(&self.slots);
                    played.played.store(true, Ordering::SeqCst);
                    slots.current = Some((id, handle.clone()));
                    slots.current_played = Some(played);
                    slots.mark_passed = false;
                }
                if !Self::start(&handle) {
                    self.fail_to_open(id, "the track ended before it could start".to_owned());
                }
            },
            Err(error) => self.fail_to_open(id, error),
        }
    }

    async fn prepare(&self, req: PlayRequest) {
        let id = req.id;
        let stale = {
            let mut slots = lock(&self.slots);
            match &slots.prepared {
                Some((held, _)) if *held == id => return,
                Some(_) => {
                    slots.prepared_played = None;
                    slots.prepared.take()
                },
                None => None,
            }
        };
        if let Some((stale_id, handle)) = stale {
            self.halt(stale_id, &handle);
        }
        match self.build_and_hand_over(req).await {
            Ok((handle, played)) => {
                let mut slots = lock(&self.slots);
                slots.prepared = Some((id, handle.clone()));
                slots.prepared_played = Some(played);
                if slots.mark_passed {
                    drop(handle.make_playable());
                }
            },
            Err(error) => tracing::warn!(%id, %error, "cannot prepare the next track"),
        }
    }

    async fn forget_prepared(&self) {
        let prepared = {
            let mut slots = lock(&self.slots);
            slots.prepared_played = None;
            slots.prepared.take()
        };
        if let Some((id, handle)) = prepared {
            self.halt(id, &handle);
        }
    }

    async fn stop(&self, id: Uuid) {
        let Some(handle) = self.handle_of(id) else {
            tracing::debug!(%id, "stop: no such track");
            return;
        };
        {
            let mut slots = lock(&self.slots);
            if slots.prepared.as_ref().is_some_and(|(held, _)| *held == id) {
                slots.prepared = None;
                slots.prepared_played = None;
            }
        }
        self.halt(id, &handle);
    }

    async fn pause(&self) {
        match self.current_handle() {
            Some(handle) if Self::hold(&handle) => {},
            _ => tracing::debug!("pause: nothing is playing"),
        }
    }

    async fn resume(&self) {
        match self.current_handle() {
            Some(handle) if Self::start(&handle) => {},
            _ => tracing::debug!("resume: nothing is playing"),
        }
    }

    async fn set_volume(&self, volume: f32) {
        match self.current_handle() {
            Some(handle) if handle.set_volume(volume).is_ok() => {},
            _ => tracing::debug!("set_volume: nothing is playing"),
        }
    }

    async fn set_looping(&self, on: bool) {
        let done = self.current_handle().is_some_and(|handle| {
            if on {
                handle.enable_loop().is_ok()
            } else {
                handle.disable_loop().is_ok()
            }
        });
        if !done {
            tracing::debug!("set_looping: nothing is playing");
        }
    }

    async fn seek(&self, id: Uuid, to: Duration) -> Result<(), TrackGone> {
        let handle = self
            .handle_of(id)
            .ok_or_else(|| TrackGone("the track is not held by the player".to_owned()))?;
        handle
            .seek(to)
            .result_async()
            .await
            .map(|_| ())
            .map_err(|e| TrackGone(e.to_string()))
    }

    async fn progress(&self, id: Uuid) -> Option<Progress> {
        let handle = self.handle_of(id)?;
        let state = tokio::time::timeout(TRACK_INFO_TIMEOUT, handle.get_info())
            .await
            .ok()?
            .ok()?;
        Some(Progress {
            position: state.position,
            play_time: state.play_time,
            volume: state.volume,
        })
    }

    async fn voice_channel(&self) -> Option<ChannelId> {
        let call = self.call()?;
        let channel = call.lock().await.current_channel()?;
        Some(ChannelId::new(channel.get()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::ops::test_support::offline_call;
    use songbird::tracks::{PlayMode, TrackState};
    use tokio::sync::mpsc::UnboundedReceiver;

    fn player() -> (
        Arc<SongbirdPlayer>,
        UnboundedReceiver<PlayerEvent>,
        Arc<AsyncMutex<Call>>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let call = offline_call();
        (
            SongbirdPlayer::on_call(call.clone(), reqwest::Client::new(), tx),
            rx,
            call,
        )
    }

    fn request(id: Uuid) -> PlayRequest {
        PlayRequest {
            id,
            link: PlayLink::Url(format!("https://example.invalid/{id}")),
            warm: None,
            volume: None,
            preload_at: None,
        }
    }

    fn current_id(p: &SongbirdPlayer) -> Option<Uuid> {
        lock(&p.slots).current.as_ref().map(|(id, _)| *id)
    }

    fn prepared_id(p: &SongbirdPlayer) -> Option<Uuid> {
        lock(&p.slots).prepared.as_ref().map(|(id, _)| *id)
    }

    #[test]
    fn a_url_link_builds_a_lazy_input() {
        let input = input_for(
            &PlayLink::Url("https://example.invalid/v".into()),
            &reqwest::Client::new(),
        );
        assert!(matches!(input, Ok(Input::Lazy(_))));
    }

    #[test]
    fn a_link_ytdlp_would_refuse_is_an_error() {
        assert!(input_for(&PlayLink::Url("--evil".into()), &reqwest::Client::new()).is_err());
    }

    #[test]
    fn a_direct_link_does_not_go_through_ytdlp() {
        let input = input_for(&PlayLink::Direct("--evil".into()), &reqwest::Client::new());
        assert!(matches!(input, Ok(Input::Lazy(_))));
    }

    #[tokio::test]
    async fn every_input_gets_the_refused_stream_retry() {
        let (player, _rx, _call) = player();
        let (inner, calls) = crate::sources::retry::refuses_once();
        let mut req = request(Uuid::new_v4());
        req.warm = Some(warm_input(Input::Lazy(inner)));
        let (track, _) = player.build(req).expect("a warm input needs no link");
        let Input::Lazy(mut source) = track.input else {
            panic!("a lazy input stays lazy");
        };
        source
            .create_async()
            .await
            .expect("the refused stream is retried");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_warm_input_of_the_wrong_kind_falls_back_to_the_link() {
        let (player, _rx, _call) = player();
        let mut req = request(Uuid::new_v4());
        req.warm = Some(Warm::new(7u32));
        assert!(player.build(req).is_ok());
    }

    #[tokio::test]
    async fn play_then_prepare_fills_both_slots() {
        let (player, _rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        assert_eq!(current_id(&player), Some(a));
        assert_eq!(prepared_id(&player), Some(b));
        assert_eq!(player.tracks_handed_to_the_call(), 2);
    }

    #[tokio::test]
    async fn playing_the_prepared_id_reuses_its_track() {
        let (player, _rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        let made = lock(&player.slots)
            .prepared
            .as_ref()
            .map(|(_, h)| h.uuid())
            .unwrap();
        player.play(request(b)).await;
        let now = lock(&player.slots)
            .current
            .as_ref()
            .map(|(_, h)| h.uuid())
            .unwrap();
        assert_eq!(now, made);
        assert_eq!(prepared_id(&player), None);
        assert_eq!(player.tracks_handed_to_the_call(), 2);
    }

    #[tokio::test]
    async fn a_stale_prepared_track_is_discarded() {
        let (player, _rx, _call) = player();
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        player.prepare(request(c)).await;
        assert_eq!(prepared_id(&player), Some(c));
        assert_eq!(*lock_any(&player.halted), vec![b]);
    }

    #[tokio::test]
    async fn forgetting_the_prepared_track_stops_it() {
        let (player, _rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        player.forget_prepared().await;
        assert_eq!(prepared_id(&player), None);
        assert_eq!(*lock_any(&player.halted), vec![b]);
    }

    #[tokio::test]
    async fn play_without_a_call_reports_a_failure() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let manager = Songbird::serenity();
        let player =
            SongbirdPlayer::for_guild(manager, GuildId::new(9), reqwest::Client::new(), tx);
        let id = Uuid::new_v4();
        player.play(request(id)).await;
        let Some(PlayerEvent::Ended(got, ending)) = rx.try_recv().ok() else {
            panic!("expected an Ended");
        };
        assert_eq!(got, id);
        assert!(matches!(
            ending.kind,
            EndKind::Failed {
                reason: FailReason::Open,
                ..
            }
        ));
        assert_eq!(current_id(&player), None);
    }

    #[tokio::test]
    async fn a_refused_link_reports_a_failure() {
        let (player, mut rx, _call) = player();
        let id = Uuid::new_v4();
        let mut req = request(id);
        req.link = PlayLink::Url("--evil".into());
        player.play(req).await;
        assert!(matches!(
            rx.try_recv().ok(),
            Some(PlayerEvent::Ended(got, _)) if got == id
        ));
    }

    #[tokio::test]
    async fn the_preload_mark_readies_the_prepared_track() {
        let (player, _rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        let other = PreloadMark {
            id: Uuid::new_v4(),
            slots: player.slots.clone(),
        };
        other.act(&EventContext::Track(&[])).await;
        assert!(!lock(&player.slots).mark_passed);
        let mark = PreloadMark {
            id: a,
            slots: player.slots.clone(),
        };
        mark.act(&EventContext::Track(&[])).await;
        assert!(lock(&player.slots).mark_passed);
    }

    #[tokio::test]
    async fn preparing_after_the_mark_readies_at_once() {
        let (player, _rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        lock(&player.slots).mark_passed = true;
        player.prepare(request(b)).await;
        assert_eq!(prepared_id(&player), Some(b));
    }

    #[tokio::test]
    async fn the_end_handler_reports_and_clears_the_slot() {
        let (player, mut rx, _call) = player();
        let a = Uuid::new_v4();
        player.play(request(a)).await;
        let handle = player.current_handle().unwrap();
        let state = TrackState {
            playing: PlayMode::Stop,
            ..TrackState::default()
        };
        let handler = end_adapter(&player, true);
        handler
            .act(&EventContext::Track(&[(&state, &handle)]))
            .await;
        assert_eq!(current_id(&player), None);
        assert!(matches!(
            rx.try_recv().ok(),
            Some(PlayerEvent::Ended(id, Ending { kind: EndKind::Stopped, .. })) if id == a
        ));
    }

    #[tokio::test]
    async fn a_forgotten_prepared_track_reports_nothing() {
        let (player, mut rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        let handle = lock(&player.slots).prepared.as_ref().unwrap().1.clone();
        let handler = end_adapter(&player, false);
        player.forget_prepared().await;
        let state = TrackState {
            playing: PlayMode::Stop,
            ..TrackState::default()
        };
        handler
            .act(&EventContext::Track(&[(&state, &handle)]))
            .await;
        assert!(rx.try_recv().is_err());
        assert_eq!(prepared_id(&player), None);
        assert_eq!(current_id(&player), Some(a));
    }

    #[tokio::test]
    async fn a_preloaded_track_reports_playable_when_it_starts() {
        let (player, mut rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        let handle = lock(&player.slots).prepared.as_ref().unwrap().1.clone();
        let playable = PlayableHandler {
            played: lock(&player.slots).prepared_played.clone().unwrap(),
            events: player.events.clone(),
        };
        let state = TrackState::default();
        playable
            .act(&EventContext::Track(&[(&state, &handle)]))
            .await;
        assert!(rx.try_recv().is_err());
        player.play(request(b)).await;
        assert_eq!(rx.try_recv().ok(), Some(PlayerEvent::Playable(b)));
    }

    #[tokio::test]
    async fn a_stopped_track_still_reports_after_the_next_one_started() {
        let (player, mut rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        let a_handle = player.current_handle().unwrap();
        let a_end = end_adapter(&player, true);
        player.stop(a).await;
        player.play(request(b)).await;
        let state = TrackState {
            playing: PlayMode::Stop,
            ..TrackState::default()
        };
        a_end
            .act(&EventContext::Track(&[(&state, &a_handle)]))
            .await;
        assert!(matches!(
            rx.try_recv().ok(),
            Some(PlayerEvent::Ended(id, Ending { kind: EndKind::Stopped, .. })) if id == a
        ));
        assert_eq!(current_id(&player), Some(b));
    }

    /// The `End` adapter of the track now in `current` (or in `prepared`).
    fn end_adapter(player: &SongbirdPlayer, current: bool) -> EndHandler {
        let slots = lock(&player.slots);
        let played = if current {
            slots.current_played.clone()
        } else {
            slots.prepared_played.clone()
        };
        EndHandler {
            played: played.expect("the slot is filled"),
            slots: player.slots.clone(),
            events: player.events.clone(),
        }
    }

    #[tokio::test]
    async fn commands_with_nothing_playing_are_not_errors() {
        let (player, _rx, _call) = player();
        player.pause().await;
        player.resume().await;
        player.set_volume(0.5).await;
        player.set_looping(true).await;
        player.stop(Uuid::new_v4()).await;
        assert!(player.seek(Uuid::new_v4(), Duration::ZERO).await.is_err());
        assert_eq!(player.progress(Uuid::new_v4()).await, None);
        assert_eq!(player.voice_channel().await, None);
    }
}
