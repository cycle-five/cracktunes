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
//! shared with the track event handlers; the call is locked only around
//! `Driver::play`, and only through the voice owner.

use crate::music::{
    guild_queue::{panic_message, NewEntry},
    ops::TRACK_INFO_TIMEOUT,
    player::{PlayLink, PlayRequest, Player, PlayerEvent, PlayerFactory, Progress, Warm},
    playing::{PlayingTrack, TrackControl, TrackListener},
    queue::QueuedTrack,
    view::{EndKind, Ending, SignalKind, TrackGone, TrackSignal, Watch},
    voice::{Voice, Voices},
};
use crack_common::{errors::CrackedError, failure::FailReason};
use crack_types::ytdl_for_url;
use futures::FutureExt;
use serenity::async_trait;
use songbird::{
    events::EventData,
    input::{HttpRequest, Input, YoutubeDl},
    tracks::{PlayMode, Track, TrackHandle, TrackState},
    Event, EventContext, EventHandler, TrackEvent,
};
use std::{
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};
use tokio::sync::mpsc::UnboundedSender;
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
        // The router never sends this to songbird; refuse rather than guess.
        PlayLink::Lavalink(_) => {
            return Err(CrackedError::Other(
                "a Lavalink-only link cannot play on songbird",
            ))
        },
    })
}

/// A warm input for `PlaySource::warmed`.
#[must_use]
pub fn warm_input(input: Input) -> Warm {
    Warm::new(input)
}

/// How a songbird track's state reads as the way its life ended.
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

/// Tells a [`TrackListener`] the moment of one kind a theme's track reaches.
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

/// A walk-on theme: a track mixed beside the queue, controlled through its
/// own songbird handle. `None`: it could not even be built.
struct ThemeControl {
    id: Uuid,
    handle: Option<TrackHandle>,
}

impl ThemeControl {
    fn handle(&self) -> Result<&TrackHandle, TrackGone> {
        self.handle
            .as_ref()
            .ok_or_else(|| TrackGone(format!("{} was never started", self.id)))
    }
}

#[async_trait]
impl TrackControl for ThemeControl {
    fn id(&self) -> Uuid {
        self.id
    }

    /// 🪤 Kinds are armed one by one, so an `Err(TrackGone)` may leave earlier
    /// kinds armed on a track that has ended. [`Watch::Cancel`] is answered to
    /// songbird with `Event::Cancel` for the signal kind just delivered, and
    /// for no other kind of the listener's; whether songbird then drops the
    /// handler is its own business, so a listener must not rely on it.
    #[expect(
        clippy::disallowed_methods,
        reason = "the guard: the handler is registered wrapped in Guarded"
    )]
    fn watch(&self, on: &[SignalKind], listener: Arc<dyn TrackListener>) -> Result<(), TrackGone> {
        let handle = self.handle()?;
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
            handle
                .add_event(event, Guarded(adapter))
                .map_err(|e| TrackGone(e.to_string()))?;
        }
        Ok(())
    }

    async fn seek(&self, to: Duration) -> Result<(), TrackGone> {
        self.handle()?
            .seek(to)
            .result_async()
            .await
            .map(|_| ())
            .map_err(|e| TrackGone(e.to_string()))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "unaudited by design, as every caller of this is today: a theme or clip, not a queue skip"
    )]
    fn stop(&self) -> Result<(), TrackGone> {
        self.handle()?.stop().map_err(|e| TrackGone(e.to_string()))
    }
}

/// The songbird track of a theme: `input` under the caller's `uuid`, at
/// `volume`, with the refused-stream retry every queue track gets.
#[expect(
    clippy::disallowed_methods,
    reason = "a walk-on theme is built here: the one place a track is made outside the queue's player"
)]
fn theme_track(input: Input, uuid: Uuid, volume: f32) -> Track {
    Track::new_with_uuid(crate::sources::retry::retry_refused(input), uuid).volume(volume)
}

/// Play `track` over `voice` rather than in the queue: a walk-on theme,
/// mixed with whatever the queue plays and gone when it ends. It is not
/// queued: the queue's order, its audit log and `/queue` never see it. `uuid`
/// is the track's id, chosen by the caller. It plays at `volume`, the guild's
/// music volume.
///
/// The input is built as the queue's player builds one: the track's warm
/// input if it has one, else its link through [`input_for`], then the
/// refused-stream retry. A link yt-dlp must not be given yields a track that
/// was never started (every control of it answers [`TrackGone`]), and so does
/// a guild with no call registered, and one whose voice Lavalink holds (#398:
/// a theme bought then is refunded as unplayable).
#[expect(
    clippy::disallowed_methods,
    reason = "a walk-on theme is mixed beside the queue on purpose; the one place a track plays outside the queue"
)]
pub async fn play_theme_beside_queue(
    voice: &Voice,
    track: QueuedTrack,
    uuid: Uuid,
    volume: f32,
) -> PlayingTrack {
    if voice.is_lent() {
        // Lavalink holds the voice: songbird has no connection to mix a theme
        // into. The theme is never started, so it reads as unplayable.
        tracing::info!(%uuid, "a theme cannot play while Lavalink holds the voice");
        return PlayingTrack::new(Arc::new(ThemeControl {
            id: uuid,
            handle: None,
        }));
    }
    let NewEntry { source, .. } = track.into_new_entry();
    let warm = source.warm.and_then(|warm| warm.take::<Input>().ok());
    let input = match warm {
        Some(input) => Ok(input),
        None => input_for(&source.link, crate::http_utils::get_client()),
    };
    // The input is built first: the lock is held only for the hand-over.
    let handle = match input {
        Ok(input) => {
            let track = theme_track(input, uuid, volume);
            voice.on_driver(|driver| driver.play(track)).await
        },
        Err(error) => {
            tracing::warn!(%uuid, %error, "a theme's link cannot be played");
            None
        },
    };
    PlayingTrack::new(Arc::new(ThemeControl { id: uuid, handle }))
}

/// Play a game's clip over `voice` rather than in the queue: like a theme,
/// it is mixed with whatever the queue plays, the queue never sees it, and it
/// is gone when it ends. `listener` hears each of `on` from the start: the
/// clip is handed to the driver paused, armed, and only then started, so a
/// short clip cannot end before anything listens.
///
/// # Errors
///
/// [`TrackGone`] if the clip was never started: no call is registered,
/// Lavalink holds the voice, or arming the listener failed.
#[expect(
    clippy::disallowed_methods,
    reason = "a game clip is mixed beside the queue on purpose, as a theme is; started here once armed"
)]
pub async fn play_clip_beside_queue(
    voice: &Voice,
    input: Input,
    volume: f32,
    on: &[SignalKind],
    listener: Arc<dyn TrackListener>,
) -> Result<PlayingTrack, TrackGone> {
    let uuid = Uuid::new_v4();
    if voice.is_lent() {
        return Err(TrackGone(
            "a clip cannot play while Lavalink holds the voice".into(),
        ));
    }
    let track = theme_track(input, uuid, volume).pause();
    let handle = voice
        .on_driver(|driver| driver.play(track))
        .await
        .ok_or_else(|| TrackGone("no voice connection to play the clip in".into()))?;
    let clip = ThemeControl {
        id: uuid,
        handle: Some(handle.clone()),
    };
    if let Err(gone) = clip.watch(on, listener) {
        let _ = handle.stop();
        return Err(gone);
    }
    handle.play().map_err(|e| TrackGone(e.to_string()))?;
    Ok(PlayingTrack::new(Arc::new(clip)))
}

/// Where the preload mark goes, on the time the track has played.
fn preload_mark(preload_at: Option<Duration>, start_at: Option<Duration>) -> Option<Duration> {
    preload_at.map(|at| at.saturating_sub(start_at.unwrap_or_default()))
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
    /// This track's end has been told to the queue, or the player has chosen
    /// to rebuild it instead. Exactly one of the two happens, so a dead handle's
    /// late `End` cannot advance the queue past a track that was rebuilt.
    reported: AtomicBool,
}

/// A promoted prepared track failed to start. True if the player may build it
/// again; false if its `End` was already told (the queue advances, so a
/// second copy would play in no slot). Claims the track either way.
fn may_rebuild_after_failed_start(flags: &Flags) -> bool {
    !flags.reported.swap(true, Ordering::SeqCst)
}

/// The track's `End` should be told now: it was played, and not told before.
fn claim_end_report(flags: &Flags) -> bool {
    flags.played.load(Ordering::SeqCst) && !flags.reported.swap(true, Ordering::SeqCst)
}

type SharedSlots = Arc<Mutex<Slots>>;

fn lock(slots: &Mutex<Slots>) -> MutexGuard<'_, Slots> {
    slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct SongbirdPlayer {
    voice: Voice,
    http: reqwest::Client,
    events: UnboundedSender<PlayerEvent>,
    slots: SharedSlots,
    /// Tracks handed to the call.
    #[cfg(test)]
    handed: std::sync::atomic::AtomicUsize,
    /// Ids passed to `halt`.
    #[cfg(test)]
    halted: Mutex<Vec<Uuid>>,
    /// The start seeks sent.
    #[cfg(test)]
    sought: Mutex<Vec<(Uuid, Duration)>>,
}

impl SongbirdPlayer {
    /// Drives whatever call songbird has registered for `voice`'s guild at
    /// each command.
    #[must_use]
    pub fn for_voice(
        voice: Voice,
        http: reqwest::Client,
        events: UnboundedSender<PlayerEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            voice,
            http,
            events,
            slots: Arc::default(),
            #[cfg(test)]
            handed: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            halted: Mutex::default(),
            #[cfg(test)]
            sought: Mutex::default(),
        })
    }

    /// The factory `Queues::new` takes in production.
    #[must_use]
    pub fn factory(voices: Voices, http: reqwest::Client) -> PlayerFactory {
        Arc::new(move |guild, events| {
            Self::for_voice(voices.of(guild), http.clone(), events) as Arc<dyn Player>
        })
    }

    #[cfg(test)]
    fn tracks_handed_to_the_call(&self) -> usize {
        self.handed.load(std::sync::atomic::Ordering::SeqCst)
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
            start_at,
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
        // A delayed event counts the time played, not the place in the song.
        if let Some(at) = preload_mark(preload_at, start_at) {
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
        // `None`: no call is registered, and the track is dropped unplayed.
        let handle = self.voice.on_driver(|driver| driver.play(track)).await?;
        #[cfg(test)]
        self.handed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

    /// [`Self::start`], at `from`. 🔑 The seek is sent first: the driver takes
    /// a track's commands in order, and mixes nothing of a track between the
    /// seek and its place, so nothing from before it is heard. A seek that
    /// fails ends the track, which the queue answers.
    fn start_from(&self, id: Uuid, handle: &TrackHandle, from: Option<Duration>) -> bool {
        if let Some(from) = from {
            #[cfg(test)]
            lock_any(&self.sought).push((id, from));
            tracing::debug!(%id, ?from, "starting part-way");
            drop(handle.seek(from));
        }
        Self::start(handle)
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
        if claim_end_report(&self.played) {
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
        let start_at = req.start_at;
        let mut announce_playable = false;
        let mut promoted_flags = None;
        let promoted = {
            let mut slots = lock(&self.slots);
            if slots.prepared.as_ref().is_some_and(|(held, _)| *held == id) {
                let prepared = slots.prepared.take();
                slots.current.clone_from(&prepared);
                slots.current_played = slots.prepared_played.take();
                if let Some(played) = &slots.current_played {
                    played.played.store(true, Ordering::SeqCst);
                    announce_playable = played.playable.load(Ordering::SeqCst);
                    promoted_flags = Some(played.clone());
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
            // With a place, the driver says `Playable` again once it is there.
            if announce_playable && start_at.is_none() {
                self.send(PlayerEvent::Playable(id));
            }
            if self.start_from(id, &handle, start_at) {
                return;
            }
            // The prepared track died before its turn (it failed to open).
            if promoted_flags
                .as_deref()
                .is_some_and(|flags| !may_rebuild_after_failed_start(flags))
            {
                // Its end was already told; the queue advances from that.
                tracing::debug!(%id, "the prepared track ended before its turn");
                return;
            }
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
                if !self.start_from(id, &handle, start_at) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::ops::test_support::GUILD;
    use serenity::all::GuildId;
    use tokio::sync::mpsc::UnboundedReceiver;

    /// A player over the offline call. The `Voices` is returned so it outlives
    /// the tracks (a track lives only as long as its call).
    fn player() -> (Arc<SongbirdPlayer>, UnboundedReceiver<PlayerEvent>, Voices) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let voices = Voices::offline();
        (
            SongbirdPlayer::for_voice(voices.of(GUILD), reqwest::Client::new(), tx),
            rx,
            voices,
        )
    }

    fn request(id: Uuid) -> PlayRequest {
        PlayRequest {
            id,
            link: PlayLink::Url(format!("https://example.invalid/{id}")),
            warm: None,
            volume: None,
            preload_at: None,
            start_at: None,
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
        let voices = Voices::new(songbird::Config::default());
        let player =
            SongbirdPlayer::for_voice(voices.of(GuildId::new(9)), reqwest::Client::new(), tx);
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
    async fn a_track_is_handed_to_the_driver_without_keeping_the_lock() {
        let (player, _rx, voices) = player();
        let voice = voices.of(GUILD);
        player.play(request(Uuid::new_v4())).await;
        tokio::time::timeout(Duration::from_millis(200), voice.channel())
            .await
            .expect("the player must not keep the call's lock");
        assert_eq!(player.tracks_handed_to_the_call(), 1);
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
    async fn a_song_with_a_place_is_sought_before_it_plays_built_or_prepared() {
        let (player, _rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let at = Duration::from_secs(60);
        player
            .play(PlayRequest {
                start_at: Some(at),
                ..request(a)
            })
            .await;
        let next = || PlayRequest {
            start_at: Some(at),
            ..request(b)
        };
        player.prepare(next()).await;
        assert_eq!(*lock_any(&player.sought), [(a, at)], "not while it waits");
        player.play(next()).await;
        assert_eq!(*lock_any(&player.sought), [(a, at), (b, at)]);
        assert_eq!(player.tracks_handed_to_the_call(), 2);
        player.play(request(Uuid::new_v4())).await;
        assert_eq!(lock_any(&player.sought).len(), 2, "no place, no seek");
    }

    /// A readied track is not playable at its place until the seek is done,
    /// which the driver then says.
    #[tokio::test]
    async fn a_preloaded_track_with_a_place_is_not_playable_as_it_starts() {
        let (player, mut rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let next = || PlayRequest {
            start_at: Some(Duration::from_secs(60)),
            ..request(b)
        };
        player.play(request(a)).await;
        player.prepare(next()).await;
        let handle = lock(&player.slots).prepared.as_ref().unwrap().1.clone();
        let playable = PlayableHandler {
            played: lock(&player.slots).prepared_played.clone().unwrap(),
            events: player.events.clone(),
        };
        let state = TrackState::default();
        let tracks = [(&state, &handle)];
        playable.act(&EventContext::Track(&tracks)).await;
        player.play(next()).await;
        assert!(rx.try_recv().is_err());
        playable.act(&EventContext::Track(&tracks)).await;
        assert_eq!(rx.try_recv().ok(), Some(PlayerEvent::Playable(b)));
    }

    /// The mark counts the time played, which starts at the place.
    #[test]
    fn the_preload_mark_of_a_late_start_comes_sooner() {
        let s = Duration::from_secs;
        assert_eq!(preload_mark(Some(s(190)), None), Some(s(190)));
        assert_eq!(preload_mark(Some(s(190)), Some(s(60))), Some(s(130)));
        assert_eq!(preload_mark(Some(s(190)), Some(s(195))), Some(s(0)));
        assert_eq!(preload_mark(None, Some(s(60))), None);
    }

    #[tokio::test]
    async fn a_promoted_track_that_ended_first_is_not_rebuilt() {
        let (player, mut rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        player.play(request(b)).await;
        let handle = player.current_handle().unwrap();
        let flags = lock(&player.slots).current_played.clone().unwrap();
        let end = end_adapter(&player, true);
        let state = TrackState {
            playing: PlayMode::Stop,
            ..TrackState::default()
        };
        end.act(&EventContext::Track(&[(&state, &handle)])).await;
        assert!(matches!(rx.try_recv().ok(), Some(PlayerEvent::Ended(id, _)) if id == b));
        assert!(
            !may_rebuild_after_failed_start(&flags),
            "the end was told; the queue advances, so no second copy may start"
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_promoted_track_rebuilt_first_keeps_its_old_end_silent() {
        let (player, mut rx, _call) = player();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        player.play(request(a)).await;
        player.prepare(request(b)).await;
        player.play(request(b)).await;
        let handle = player.current_handle().unwrap();
        let flags = lock(&player.slots).current_played.clone().unwrap();
        let end = end_adapter(&player, true);
        assert!(may_rebuild_after_failed_start(&flags));
        let state = TrackState {
            playing: PlayMode::Stop,
            ..TrackState::default()
        };
        end.act(&EventContext::Track(&[(&state, &handle)])).await;
        assert!(rx.try_recv().is_err(), "the dead handle must stay silent");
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
    }

    // ---- themes, adapters and the panic guard (moved here from `playing`) ----

    use crate::music::{ops::test_support::titled, player::PlaySource, queue::new_track};
    use serenity::all::UserId;

    fn parse_failure() -> songbird::tracks::PlayError {
        use symphonia::core::errors::Error as SymphoniaError;
        songbird::tracks::PlayError::Parse(Arc::new(SymphoniaError::Unsupported("nope")))
    }

    fn state(playing: PlayMode) -> TrackState {
        TrackState {
            playing,
            position: Duration::from_secs(3),
            play_time: Duration::from_secs(4),
            ..TrackState::default()
        }
    }

    // 🪤 songbird plays nothing on an unconnected `Call` (its mixer only runs
    // with a voice connection, and the test-only config that skips one is not
    // public), so no track ever starts or ends here. The adapters are driven
    // through `act` with the context songbird would build; what songbird does
    // with a registration is songbird's own tested business.

    /// A track on an offline call, and the call (a track lives only as long as
    /// its call).
    async fn offline_track() -> (Voices, TrackHandle) {
        let (player, _rx, voices) = player();
        player.play(request(Uuid::new_v4())).await;
        let handle = player.current_handle().expect("the track is current");
        (voices, handle)
    }

    async fn theme_on(voice: &Voice, id: Uuid) -> PlayingTrack {
        play_theme_beside_queue(
            voice,
            new_track(
                PlaySource::url("https://example.invalid/theme"),
                Some(titled("theme")),
                Some(UserId::new(9)),
            ),
            id,
            1.0,
        )
        .await
    }

    #[tokio::test]
    async fn a_theme_plays_beside_the_queue_under_its_own_id() {
        let voices = Voices::offline();
        let id = Uuid::from_u128(42);
        let theme = theme_on(&voices.of(GUILD), id).await;
        assert_eq!(theme.id(), id);
        // It is armed on a live track: watching it is not "gone".
        assert_eq!(
            theme.watch(&[SignalKind::Ended], records(Watch::Keep)),
            Ok(())
        );
    }

    /// It plays at the guild's music volume, not songbird's 1.0.
    #[test]
    fn a_theme_track_carries_its_id_and_the_guild_volume() {
        let id = Uuid::from_u128(43);
        let input = input_for(
            &PlayLink::Url("https://example.invalid/theme".into()),
            &reqwest::Client::new(),
        )
        .unwrap();
        let track = theme_track(input, id, 0.3);
        assert_eq!((track.uuid, track.volume), (id, 0.3));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test: stopping a track is what is being tested"
    )]
    #[tokio::test]
    async fn a_theme_with_a_link_ytdlp_would_refuse_is_never_started() {
        let voices = Voices::offline();
        let theme = play_theme_beside_queue(
            &voices.of(GUILD),
            new_track(PlaySource::url("--evil"), None, None),
            Uuid::from_u128(44),
            1.0,
        )
        .await;
        assert!(theme.stop().is_err());
        assert!(theme.seek(Duration::from_secs(1)).await.is_err());
        assert!(theme
            .watch(&[SignalKind::Ended], records(Watch::Keep))
            .is_err());
    }

    #[tokio::test]
    async fn an_ending_maps_songbird_modes() {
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

    #[tokio::test]
    async fn any_track_playing_reads_the_event_list() {
        let (_call, handle) = offline_track().await;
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

    struct Records {
        seen: Mutex<Vec<TrackSignal>>,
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
            seen: Mutex::default(),
            answer,
        })
    }

    /// What a listener armed for `kind` is told when songbird reports `playing`.
    async fn told(kind: SignalKind, playing: PlayMode) -> Vec<TrackSignal> {
        let (_call, handle) = offline_track().await;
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
        let (_call, handle) = offline_track().await;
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

    #[expect(
        clippy::disallowed_methods,
        reason = "test: stop is the way to see whether the track is gone"
    )]
    #[tokio::test]
    async fn watching_an_ended_theme_is_track_gone() {
        let voices = Voices::offline();
        let theme = theme_on(&voices.of(GUILD), Uuid::from_u128(45)).await;
        // A track ends with its driver: dropping the call is the one way to end
        // one offline. The driver takes a moment to wind down.
        drop(voices);
        let mut gone = false;
        for _ in 0..100 {
            if theme.stop().is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "stop() never reported the track gone");
        assert!(matches!(
            theme.watch(&[SignalKind::Ended], records(Watch::Keep)),
            Err(TrackGone(_))
        ));
        assert!(matches!(
            theme.seek(Duration::from_secs(1)).await,
            Err(TrackGone(_))
        ));
    }

    // ---- the panic guard ----

    struct Panics;

    #[async_trait]
    impl EventHandler for Panics {
        async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
            panic!("a handler that panics")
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
            self.0.fetch_add(1, Ordering::SeqCst);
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
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let voices = Voices::offline();
        let voice = voices.of(GUILD);
        let every_tick = || Event::Periodic(Duration::from_millis(20), None);
        if guard_the_panic {
            assert!(voice.add_handler(every_tick(), Panics).await);
        } else {
            voice
                .on_driver(|driver| driver.add_global_event(every_tick(), Panics))
                .await
                .expect("the offline call is registered");
        }
        assert!(voice.add_handler(every_tick(), Counts(ticks.clone())).await);

        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = ticks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = ticks.load(Ordering::SeqCst);
        drop(voice);
        drop(voices);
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
}
