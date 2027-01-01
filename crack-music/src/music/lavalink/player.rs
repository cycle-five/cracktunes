//! A guild's [`Player`] on a Lavalink node.
//!
//! Each track is played with the queue entry's id as its `userData`, so the
//! node's events name the entry they are about. Before its first track the
//! player borrows the guild's voice session from songbird ([`SessionLender`])
//! and hands it to the node; [`LavalinkPlayer::release`] gives it back.
//!
//! The events follow the songbird player's contract: `Playable` when a track
//! starts; `Errored` then `Ended(Failed)` when it fails; exactly one `Ended`
//! for every track played, the one `stop` ends included.

use super::{
    model::{EndReason, Event, PlayerUpdate, Track, UpdateTrack, UserData, VoiceState},
    node::{NodeApi, NodeEvent, Subscription},
};
use crate::music::{
    ops::TRACK_INFO_TIMEOUT,
    player::{PlayLink, PlayRequest, Player, PlayerEvent, Progress},
    view::{EndKind, Ending, TrackGone},
    voice::{Voice, VoiceSession},
};
use crack_common::failure::FailReason;
use serenity::{all::GuildId, async_trait};
use std::{
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};
use tokio::sync::{mpsc::UnboundedSender, OnceCell};
use uuid::Uuid;

/// Who lends the player a voice session: the guild's [`Voice`], or a fake.
#[async_trait]
pub trait SessionLender: Send + Sync + 'static {
    /// Disconnect songbird and hand over its session; `None` if there is none.
    async fn lend(&self) -> Option<VoiceSession>;
    /// songbird connects again. `false` if it could not.
    async fn reclaim(&self) -> bool;
    fn is_lent(&self) -> bool;
}

#[async_trait]
impl SessionLender for Voice {
    async fn lend(&self) -> Option<VoiceSession> {
        self.lend_session().await
    }

    async fn reclaim(&self) -> bool {
        self.reclaim_session().await
    }

    fn is_lent(&self) -> bool {
        Voice::is_lent(self)
    }
}

/// What the node is asked to load for a link.
#[must_use]
pub fn identifier(link: &PlayLink) -> String {
    match link {
        PlayLink::Url(url) | PlayLink::Direct(url) | PlayLink::Lavalink(url) => url.clone(),
        // 🔒 The prefix keeps search text from being read as a link.
        PlayLink::Search(text) => format!("ytsearch:{text}"),
    }
}

/// The queue's volume (1.0 is the track's own level) as Lavalink's (100).
#[must_use]
pub fn lavalink_volume(volume: f32) -> u16 {
    let scaled = (volume * 100.0).round().clamp(0.0, 1000.0);
    // In 0..=1000 after the clamp; NaN clamps to NaN, and `as` reads it as 0.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=1000 just above"
    )]
    let out = scaled as u16;
    out
}

fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn ending(position: Duration, kind: EndKind) -> Ending {
    // The node reports no play time; a track that was not sought has played
    // as long as its position says.
    Ending {
        play_time: position,
        position,
        kind,
    }
}

fn failed(reason: FailReason, error: impl Into<String>) -> EndKind {
    EndKind::Failed {
        reason,
        error: error.into(),
    }
}

type Loaded = Result<Track, String>;

async fn load(node: &dyn NodeApi, link: &PlayLink) -> Loaded {
    node.load(&identifier(link))
        .await
        .map_err(|e| e.to_string())?
        .into_track()
}

struct Current {
    id: Uuid,
    encoded: String,
    started: bool,
    /// Why it failed, once an exception said so: what its end reports.
    failure: Option<(FailReason, String)>,
}

#[derive(Default)]
struct State {
    current: Option<Current>,
    prepared: Option<(Uuid, Arc<OnceCell<Loaded>>)>,
    /// The voice session is lent to the node.
    connected: bool,
    looping: bool,
    volume: Option<f32>,
    /// The last position the node reported for the current track.
    position: Duration,
}

/// One guild's player on a Lavalink node.
pub struct LavalinkPlayer {
    guild: GuildId,
    node: Arc<dyn NodeApi>,
    voice: Arc<dyn SessionLender>,
    events: UnboundedSender<PlayerEvent>,
    subscription: Subscription,
    state: Mutex<State>,
}

impl std::fmt::Debug for LavalinkPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LavalinkPlayer")
            .field("guild", &self.guild)
            .finish_non_exhaustive()
    }
}

impl LavalinkPlayer {
    /// A player for `guild`, listening to the node from now on.
    pub fn new(
        guild: GuildId,
        node: Arc<dyn NodeApi>,
        voice: Arc<dyn SessionLender>,
        events: UnboundedSender<PlayerEvent>,
    ) -> Arc<Self> {
        let (subscription, mut node_events) = node.subscribe(guild);
        let player = Arc::new(Self {
            guild,
            node,
            voice,
            events,
            subscription,
            state: Mutex::new(State::default()),
        });
        // Weak: the player's own task must not keep it alive.
        let weak: Weak<Self> = Arc::downgrade(&player);
        tokio::spawn(async move {
            while let Some(event) = node_events.recv().await {
                let Some(player) = weak.upgrade() else { return };
                player.on_node(event).await;
            }
        });
        player
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn send(&self, event: PlayerEvent) {
        // A dropped receiver means the queue is gone; nothing to tell.
        let _ = self.events.send(event);
    }

    fn fail_to_open(&self, id: Uuid, error: String) {
        tracing::warn!(guild = %self.guild, %id, %error, "Lavalink cannot start a track");
        self.send(PlayerEvent::Ended(
            id,
            ending(Duration::ZERO, failed(FailReason::Open, error)),
        ));
    }

    /// Whether the node holds the guild's voice session.
    #[must_use]
    pub fn holds_voice(&self) -> bool {
        self.st().connected
    }

    /// Whether the node can take a track now.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.node.ready()
    }

    /// Borrow the voice session and hand it to the node, unless it has it.
    async fn ensure_voice(&self) -> Result<(), String> {
        if self.st().connected && self.voice.is_lent() {
            return Ok(());
        }
        let session = self
            .voice
            .lend()
            .await
            .ok_or_else(|| "there is no voice connection to hand to Lavalink".to_owned())?;
        let update = PlayerUpdate {
            voice: Some(VoiceState {
                token: session.token,
                endpoint: session.endpoint,
                session_id: session.session_id,
                channel_id: session.channel.to_string(),
            }),
            ..PlayerUpdate::default()
        };
        if let Err(error) = self.node.update(self.guild, &update).await {
            // Give it straight back: songbird plays on.
            self.voice.reclaim().await;
            return Err(error.to_string());
        }
        self.st().connected = true;
        Ok(())
    }

    /// Stop playing, give the voice session back to songbird and forget the
    /// node's player. A current track (there should be none) ends `Stopped`.
    pub async fn release(&self) {
        let (held, current, position) = {
            let mut st = self.st();
            let held = std::mem::take(&mut st.connected);
            (held, st.current.take(), st.position)
        };
        if let Some(current) = current {
            self.send(PlayerEvent::Ended(
                current.id,
                ending(position, EndKind::Stopped),
            ));
        }
        if held {
            if let Err(error) = self.node.destroy(self.guild).await {
                tracing::warn!(guild = %self.guild, %error, "could not destroy the Lavalink player");
            }
        }
        self.voice.reclaim().await;
    }

    /// The current track's id, if `track` is it.
    fn current_is(st: &State, track: &Track) -> Option<Uuid> {
        let current = st.current.as_ref()?;
        let ours = match track.user_data.crack_id {
            Some(id) => id == current.id,
            None => track.encoded == current.encoded,
        };
        ours.then_some(current.id)
    }

    /// End the current track `id` with `kind`, if it is still current.
    fn report(&self, id: Uuid, kind: EndKind) {
        let position = {
            let mut st = self.st();
            if st.current.as_ref().is_none_or(|c| c.id != id) {
                return;
            }
            st.current = None;
            st.position
        };
        self.send(PlayerEvent::Ended(id, ending(position, kind)));
    }

    /// The node lost what it was playing: end the current track as broken
    /// off and give the voice back to songbird.
    async fn lose_voice(&self, why: String) {
        let (current, position) = {
            let mut st = self.st();
            st.connected = false;
            (st.current.take(), st.position)
        };
        tracing::warn!(guild = %self.guild, %why, "Lavalink lost the voice connection");
        if let Some(current) = current {
            let kind = failed(FailReason::BrokeOff, why);
            self.send(PlayerEvent::Errored(
                current.id,
                ending(position, kind.clone()),
            ));
            self.send(PlayerEvent::Ended(current.id, ending(position, kind)));
        }
        self.voice.reclaim().await;
    }

    async fn on_node(&self, event: NodeEvent) {
        match event {
            NodeEvent::Update(state) => {
                self.st().position = Duration::from_millis(state.position);
            },
            NodeEvent::SessionLost => {
                if self.st().connected {
                    self.lose_voice("the Lavalink node lost its session".to_owned())
                        .await;
                }
            },
            NodeEvent::Event(event) => self.on_event(*event).await,
        }
    }

    async fn on_event(&self, event: Event) {
        match event {
            Event::TrackStartEvent { track, .. } => {
                let started = {
                    let mut st = self.st();
                    let id = Self::current_is(&st, &track);
                    match (id, st.current.as_mut()) {
                        (Some(id), Some(current)) if !current.started => {
                            current.started = true;
                            Some(id)
                        },
                        _ => None,
                    }
                };
                if let Some(id) = started {
                    self.send(PlayerEvent::Playable(id));
                }
            },
            Event::TrackEndEvent { track, reason, .. } => {
                let (id, failure, looping) = {
                    let st = self.st();
                    let Some(id) = Self::current_is(&st, &track) else {
                        return;
                    };
                    let failure = st.current.as_ref().and_then(|c| c.failure.clone());
                    (id, failure, st.looping)
                };
                let kind = match (reason, failure) {
                    // Only a track we replaced ends so, and it was reported.
                    (EndReason::Replaced, _) => return,
                    (EndReason::Finished, None) if looping => {
                        self.replay(id, track.encoded).await;
                        return;
                    },
                    (EndReason::Finished, None) => EndKind::Finished,
                    (_, Some((reason, error))) => failed(reason, error),
                    (EndReason::LoadFailed, None) => {
                        failed(FailReason::Open, "Lavalink could not load the track")
                    },
                    (EndReason::Stopped | EndReason::Cleanup, None) => EndKind::Stopped,
                };
                self.report(id, kind);
            },
            Event::TrackExceptionEvent {
                track, exception, ..
            } => {
                let errored = {
                    let mut st = self.st();
                    let position = st.position;
                    let id = Self::current_is(&st, &track);
                    match (id, st.current.as_mut()) {
                        (Some(id), Some(current)) => {
                            let reason = if current.started {
                                FailReason::BrokeOff
                            } else {
                                FailReason::Open
                            };
                            let error = exception.describe();
                            current.failure = Some((reason, error.clone()));
                            Some((id, ending(position, failed(reason, error))))
                        },
                        _ => None,
                    }
                };
                // The node ends the track next; its end reports the failure.
                if let Some((id, ending)) = errored {
                    self.send(PlayerEvent::Errored(id, ending));
                }
            },
            Event::TrackStuckEvent {
                track,
                threshold_ms,
                ..
            } => {
                let (id, position) = {
                    let st = self.st();
                    let Some(id) = Self::current_is(&st, &track) else {
                        return;
                    };
                    (id, st.position)
                };
                let kind = failed(
                    FailReason::BrokeOff,
                    format!("the stream stalled for {threshold_ms} ms"),
                );
                self.send(PlayerEvent::Errored(id, ending(position, kind.clone())));
                self.report(id, kind);
                self.halt().await;
            },
            Event::WebSocketClosedEvent {
                code,
                reason,
                by_remote,
                ..
            } => {
                if !self.st().connected {
                    // Ours, from a release.
                    return;
                }
                let by = if by_remote { "Discord" } else { "Lavalink" };
                self.lose_voice(format!(
                    "{by} closed the voice connection ({code}: {reason})"
                ))
                .await;
            },
            Event::Other => {},
        }
    }

    /// Play `encoded` again for a looping track.
    async fn replay(&self, id: Uuid, encoded: String) {
        let update = PlayerUpdate {
            track: Some(UpdateTrack {
                encoded: Some(encoded),
                user_data: Some(UserData { crack_id: Some(id) }),
            }),
            ..PlayerUpdate::default()
        };
        if let Err(error) = self.node.update(self.guild, &update).await {
            self.report(id, failed(FailReason::BrokeOff, error.to_string()));
        }
    }

    /// Stop the node's player, best effort.
    async fn halt(&self) {
        let update = PlayerUpdate {
            track: Some(UpdateTrack {
                encoded: None,
                user_data: None,
            }),
            ..PlayerUpdate::default()
        };
        if let Err(error) = self.node.update(self.guild, &update).await {
            tracing::debug!(guild = %self.guild, %error, "could not stop the Lavalink player");
        }
    }

    async fn patch(&self, update: PlayerUpdate, what: &str) {
        if let Err(error) = self.node.update(self.guild, &update).await {
            tracing::warn!(guild = %self.guild, %error, "Lavalink {what} failed");
        }
    }

    fn current_id(&self) -> Option<Uuid> {
        self.st().current.as_ref().map(|c| c.id)
    }
}

impl Drop for LavalinkPlayer {
    fn drop(&mut self) {
        self.node.unsubscribe(self.guild, self.subscription);
        let connected = self.state.get_mut().map_or(true, |st| st.connected);
        if !connected {
            return;
        }
        // The queue is gone (the bot left): free the node's player too.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (node, guild) = (self.node.clone(), self.guild);
            runtime.spawn(async move {
                let _ = node.destroy(guild).await;
            });
        }
    }
}

#[async_trait]
impl Player for LavalinkPlayer {
    async fn play(&self, req: PlayRequest) {
        let PlayRequest {
            id,
            link,
            volume,
            start_at,
            ..
        } = req;
        let (stale, prepared, volume) = {
            let mut st = self.st();
            let stale = st.current.take().filter(|c| c.id != id);
            let prepared = match st.prepared.take() {
                Some((held, cell)) if held == id => Some(cell),
                other => {
                    st.prepared = other;
                    None
                },
            };
            if volume.is_some() {
                st.volume = volume;
            }
            (stale, prepared, st.volume)
        };
        if let Some(stale) = stale {
            // The queue stops a track before it plays the next; this one was
            // not, so it is told here, once.
            let position = self.st().position;
            self.send(PlayerEvent::Ended(
                stale.id,
                ending(position, EndKind::Stopped),
            ));
        }
        if let Err(error) = self.ensure_voice().await {
            self.fail_to_open(id, error);
            return;
        }
        let loaded = match prepared {
            Some(cell) => cell
                .get_or_init(|| load(self.node.as_ref(), &link))
                .await
                .clone(),
            None => load(self.node.as_ref(), &link).await,
        };
        let track = match loaded {
            Ok(track) => track,
            Err(error) => {
                self.fail_to_open(id, error);
                return;
            },
        };
        {
            let mut st = self.st();
            st.current = Some(Current {
                id,
                encoded: track.encoded.clone(),
                started: false,
                failure: None,
            });
            st.position = start_at.unwrap_or_default();
        }
        let update = PlayerUpdate {
            track: Some(UpdateTrack {
                encoded: Some(track.encoded),
                user_data: Some(UserData { crack_id: Some(id) }),
            }),
            volume: volume.map(lavalink_volume),
            paused: Some(false),
            position: start_at.map(ms),
            ..PlayerUpdate::default()
        };
        if let Err(error) = self.node.update(self.guild, &update).await {
            let mut st = self.st();
            if st.current.as_ref().is_some_and(|c| c.id == id) {
                st.current = None;
                drop(st);
                self.fail_to_open(id, error.to_string());
            }
        }
    }

    async fn prepare(&self, req: PlayRequest) {
        let cell = {
            let mut st = self.st();
            if st
                .prepared
                .as_ref()
                .is_some_and(|(held, _)| *held == req.id)
            {
                return;
            }
            let cell = Arc::new(OnceCell::new());
            st.prepared = Some((req.id, cell.clone()));
            cell
        };
        // Loaded in the background; `play` waits for it if it must.
        let node = self.node.clone();
        tokio::spawn(async move {
            let loaded = cell.get_or_init(|| load(node.as_ref(), &req.link)).await;
            if let Err(error) = loaded {
                tracing::debug!(id = %req.id, %error, "Lavalink could not load the next track");
            }
        });
    }

    async fn forget_prepared(&self) {
        self.st().prepared = None;
    }

    async fn stop(&self, id: Uuid) {
        let (stopped, position) = {
            let mut st = self.st();
            if st.prepared.as_ref().is_some_and(|(held, _)| *held == id) {
                st.prepared = None;
            }
            let stopped = st
                .current
                .take_if(|c| c.id == id)
                .map(|c| c.failure.map_or(EndKind::Stopped, |(r, e)| failed(r, e)));
            (stopped, st.position)
        };
        let Some(kind) = stopped else {
            tracing::debug!(%id, "stop: no such Lavalink track");
            return;
        };
        self.send(PlayerEvent::Ended(id, ending(position, kind)));
        self.halt().await;
    }

    async fn pause(&self) {
        if self.current_id().is_none() {
            tracing::debug!("pause: nothing is playing on Lavalink");
            return;
        }
        self.patch(
            PlayerUpdate {
                paused: Some(true),
                ..PlayerUpdate::default()
            },
            "pause",
        )
        .await;
    }

    async fn resume(&self) {
        if self.current_id().is_none() {
            tracing::debug!("resume: nothing is playing on Lavalink");
            return;
        }
        self.patch(
            PlayerUpdate {
                paused: Some(false),
                ..PlayerUpdate::default()
            },
            "resume",
        )
        .await;
    }

    async fn set_volume(&self, volume: f32) {
        self.st().volume = Some(volume);
        if self.current_id().is_some() {
            self.patch(
                PlayerUpdate {
                    volume: Some(lavalink_volume(volume)),
                    ..PlayerUpdate::default()
                },
                "volume",
            )
            .await;
        }
    }

    async fn set_looping(&self, on: bool) {
        self.st().looping = on;
    }

    async fn seek(&self, id: Uuid, to: Duration) -> Result<(), TrackGone> {
        if self.current_id() != Some(id) {
            return Err(TrackGone("the track is not playing on Lavalink".to_owned()));
        }
        self.node
            .update(
                self.guild,
                &PlayerUpdate {
                    position: Some(ms(to)),
                    ..PlayerUpdate::default()
                },
            )
            .await
            .map_err(|e| TrackGone(e.to_string()))?;
        self.st().position = to;
        Ok(())
    }

    async fn progress(&self, id: Uuid) -> Option<Progress> {
        if self.current_id() != Some(id) {
            return None;
        }
        let asked = tokio::time::timeout(TRACK_INFO_TIMEOUT, self.node.player(self.guild)).await;
        let st = self.st();
        let position = match asked {
            Ok(Ok(info)) => Duration::from_millis(info.state.position),
            // The last reported position will do.
            _ => st.position,
        };
        Some(Progress {
            position,
            play_time: position,
            volume: st.volume.unwrap_or(1.0),
        })
    }
}

#[cfg(test)]
pub(super) mod fakes {
    //! A scripted node and voice for the player's and the router's tests.

    use super::SessionLender;
    use crate::music::{
        lavalink::{
            model::{
                LoadResult, PlayerInfo, PlayerState, PlayerUpdate, Track, TrackInfo, UserData,
            },
            node::{NodeApi, NodeError, NodeEvent, Subscription},
        },
        voice::VoiceSession,
    };
    use serenity::{
        all::{ChannelId, GuildId},
        async_trait,
    };
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Mutex,
        },
    };
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

    #[derive(Debug, Clone, PartialEq)]
    pub enum NodeCall {
        Load(String),
        Update(PlayerUpdate),
        Player,
        Destroy,
    }

    /// A track the fake node loads for `identifier`.
    pub fn track(identifier: &str) -> Track {
        Track {
            encoded: format!("enc:{identifier}"),
            info: TrackInfo {
                identifier: identifier.to_owned(),
                is_seekable: true,
                author: "a".into(),
                length: 1000,
                is_stream: false,
                title: "t".into(),
                uri: None,
                artwork_url: None,
                source_name: "youtube".into(),
            },
            user_data: UserData::default(),
        }
    }

    pub struct FakeNode {
        pub ready: AtomicBool,
        pub fail_updates: AtomicBool,
        pub calls: Mutex<Vec<NodeCall>>,
        pub loads: Mutex<HashMap<String, LoadResult>>,
        pub position: Mutex<Option<u64>>,
        pub events: Mutex<Option<UnboundedSender<NodeEvent>>>,
    }

    impl FakeNode {
        pub fn new() -> Self {
            Self {
                ready: AtomicBool::new(true),
                fail_updates: AtomicBool::new(false),
                calls: Mutex::default(),
                loads: Mutex::default(),
                position: Mutex::default(),
                events: Mutex::default(),
            }
        }

        pub fn calls(&self) -> Vec<NodeCall> {
            self.calls.lock().unwrap().clone()
        }

        pub fn updates(&self) -> Vec<PlayerUpdate> {
            self.calls()
                .into_iter()
                .filter_map(|c| match c {
                    NodeCall::Update(u) => Some(u),
                    _ => None,
                })
                .collect()
        }

        pub fn emit(&self, event: NodeEvent) {
            let events = self.events.lock().unwrap();
            events
                .as_ref()
                .expect("a subscriber")
                .send(event)
                .expect("the player listens");
        }

        fn record(&self, call: NodeCall) {
            self.calls.lock().unwrap().push(call);
        }
    }

    #[async_trait]
    impl NodeApi for FakeNode {
        fn ready(&self) -> bool {
            self.ready.load(Ordering::SeqCst)
        }

        async fn load(&self, identifier: &str) -> Result<LoadResult, NodeError> {
            self.record(NodeCall::Load(identifier.to_owned()));
            Ok(self
                .loads
                .lock()
                .unwrap()
                .get(identifier)
                .cloned()
                .unwrap_or_else(|| LoadResult::Track(track(identifier))))
        }

        async fn update(&self, _guild: GuildId, update: &PlayerUpdate) -> Result<(), NodeError> {
            self.record(NodeCall::Update(update.clone()));
            if self.fail_updates.load(Ordering::SeqCst) {
                Err(NodeError::Status(500, "boom".into()))
            } else {
                Ok(())
            }
        }

        async fn player(&self, _guild: GuildId) -> Result<PlayerInfo, NodeError> {
            self.record(NodeCall::Player);
            match *self.position.lock().unwrap() {
                Some(position) => Ok(PlayerInfo {
                    track: None,
                    state: PlayerState {
                        position,
                        connected: true,
                    },
                }),
                None => Err(NodeError::NotReady),
            }
        }

        async fn destroy(&self, _guild: GuildId) -> Result<(), NodeError> {
            self.record(NodeCall::Destroy);
            Ok(())
        }

        fn subscribe(&self, _guild: GuildId) -> (Subscription, UnboundedReceiver<NodeEvent>) {
            let (tx, rx) = unbounded_channel();
            *self.events.lock().unwrap() = Some(tx);
            (Subscription::fake(), rx)
        }

        fn unsubscribe(&self, _guild: GuildId, _subscription: Subscription) {}
    }

    /// A voice that lends a fixed session, or none.
    pub struct FakeVoice {
        pub has_session: AtomicBool,
        pub lent: AtomicBool,
        pub lends: AtomicUsize,
        pub reclaims: AtomicUsize,
    }

    impl FakeVoice {
        pub fn new(has_session: bool) -> Self {
            Self {
                has_session: AtomicBool::new(has_session),
                lent: AtomicBool::new(false),
                lends: AtomicUsize::new(0),
                reclaims: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl SessionLender for FakeVoice {
        async fn lend(&self) -> Option<VoiceSession> {
            if !self.has_session.load(Ordering::SeqCst) {
                return None;
            }
            self.lends.fetch_add(1, Ordering::SeqCst);
            self.lent.store(true, Ordering::SeqCst);
            Some(VoiceSession {
                endpoint: "endpoint".into(),
                session_id: "session".into(),
                token: "token".into(),
                channel: ChannelId::new(9),
            })
        }

        async fn reclaim(&self) -> bool {
            if self.lent.swap(false, Ordering::SeqCst) {
                self.reclaims.fetch_add(1, Ordering::SeqCst);
            }
            true
        }

        fn is_lent(&self) -> bool {
            self.lent.load(Ordering::SeqCst)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::{track, FakeNode, FakeVoice, NodeCall};
    use super::*;
    use crate::music::lavalink::model::{EndReason, Exception, LoadResult, PlayerState, Severity};
    use std::sync::atomic::Ordering;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    const GUILD: GuildId = GuildId::new(7);
    const URL: &str = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";

    struct Rig {
        player: Arc<LavalinkPlayer>,
        node: Arc<FakeNode>,
        voice: Arc<FakeVoice>,
        events: UnboundedReceiver<PlayerEvent>,
    }

    fn rig_with(voice: bool) -> Rig {
        let node = Arc::new(FakeNode::new());
        let voice = Arc::new(FakeVoice::new(voice));
        let (tx, events) = unbounded_channel();
        let player = LavalinkPlayer::new(GUILD, node.clone(), voice.clone(), tx);
        Rig {
            player,
            node,
            voice,
            events,
        }
    }

    fn rig() -> Rig {
        rig_with(true)
    }

    fn request(id: Uuid) -> PlayRequest {
        PlayRequest {
            id,
            link: PlayLink::Url(URL.to_owned()),
            warm: None,
            volume: Some(0.5),
            preload_at: None,
            start_at: None,
        }
    }

    /// The node's track as it echoes it in events about `id`.
    fn echoed(id: Uuid) -> Track {
        Track {
            user_data: UserData { crack_id: Some(id) },
            ..track(URL)
        }
    }

    fn event(event: Event) -> NodeEvent {
        NodeEvent::Event(Box::new(event))
    }

    fn end(id: Uuid, reason: EndReason) -> NodeEvent {
        event(Event::TrackEndEvent {
            guild_id: "7".into(),
            track: echoed(id),
            reason,
        })
    }

    /// Every event the player has sent once the node's events are handled.
    async fn drain(rig: &mut Rig) -> Vec<PlayerEvent> {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut out = Vec::new();
        while let Ok(event) = rig.events.try_recv() {
            out.push(event);
        }
        out
    }

    fn kind_of(event: &PlayerEvent) -> (&'static str, Uuid, Option<EndKind>) {
        match event {
            PlayerEvent::Playable(id) => ("playable", *id, None),
            PlayerEvent::Errored(id, e) => ("errored", *id, Some(e.kind.clone())),
            PlayerEvent::Ended(id, e) => ("ended", *id, Some(e.kind.clone())),
        }
    }

    #[test]
    fn identifiers_and_volumes() {
        assert_eq!(identifier(&PlayLink::Url(URL.into())), URL);
        assert_eq!(
            identifier(&PlayLink::Search("-v song".into())),
            "ytsearch:-v song"
        );
        assert_eq!(lavalink_volume(1.0), 100);
        assert_eq!(lavalink_volume(0.255), 26);
        assert_eq!(lavalink_volume(-1.0), 0);
        assert_eq!(lavalink_volume(50.0), 1000);
        assert_eq!(lavalink_volume(f32::NAN), 0);
    }

    #[tokio::test]
    async fn a_track_with_a_place_starts_there_with_its_first_update() {
        let rig = rig();
        let id = Uuid::new_v4();
        rig.player
            .play(PlayRequest {
                start_at: Some(Duration::from_secs(60)),
                ..request(id)
            })
            .await;
        let updates = rig.node.updates();
        assert_eq!(updates.len(), 2);
        assert!(updates[1].track.is_some());
        assert_eq!(updates[1].position, Some(60_000));
        // The node does not answer: the place is the last it knows.
        let progress = rig.player.progress(id).await.expect("playing");
        assert_eq!(progress.position, Duration::from_secs(60));
        rig.player.play(request(Uuid::new_v4())).await;
        assert_eq!(rig.node.updates().last().expect("played").position, None);
    }

    #[tokio::test]
    async fn a_track_borrows_the_voice_plays_and_reports_its_life() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        assert!(rig.player.holds_voice());
        assert_eq!(rig.voice.lends.load(Ordering::SeqCst), 1);
        let updates = rig.node.updates();
        assert_eq!(updates.len(), 2);
        let voice = updates[0].voice.as_ref().expect("the voice goes first");
        assert_eq!(voice.channel_id, "9");
        let played = updates[1].track.as_ref().expect("then the track");
        assert_eq!(
            played.encoded.as_deref(),
            Some("enc:https://www.youtube.com/watch?v=dQw4w9WgXcQ")
        );
        assert_eq!(played.user_data, Some(UserData { crack_id: Some(id) }));
        assert_eq!(updates[1].volume, Some(50));

        rig.node.emit(event(Event::TrackStartEvent {
            guild_id: "7".into(),
            track: echoed(id),
        }));
        rig.node.emit(NodeEvent::Update(PlayerState {
            position: 4000,
            connected: true,
        }));
        rig.node.emit(end(id, EndReason::Finished));
        let events = drain(&mut rig).await;
        assert_eq!(
            events,
            vec![
                PlayerEvent::Playable(id),
                PlayerEvent::Ended(id, ending(Duration::from_secs(4), EndKind::Finished)),
            ]
        );

        // A second track does not borrow the voice again.
        rig.player.play(request(Uuid::new_v4())).await;
        assert_eq!(rig.voice.lends.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn no_voice_means_the_track_cannot_open() {
        let mut rig = rig_with(false);
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        assert!(rig.node.updates().is_empty());
        let events = drain(&mut rig).await;
        assert!(matches!(
            kind_of(&events[0]),
            ("ended", i, Some(EndKind::Failed { reason: FailReason::Open, .. })) if i == id
        ));
    }

    #[tokio::test]
    async fn a_refused_voice_hand_over_gives_the_voice_back() {
        let mut rig = rig();
        rig.node.fail_updates.store(true, Ordering::SeqCst);
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        assert!(!rig.player.holds_voice());
        assert_eq!(rig.voice.reclaims.load(Ordering::SeqCst), 1);
        assert_eq!(drain(&mut rig).await.len(), 1);
    }

    #[tokio::test]
    async fn a_load_error_ends_the_track_with_its_message() {
        let mut rig = rig();
        rig.node.loads.lock().unwrap().insert(
            URL.to_owned(),
            LoadResult::Error(Exception {
                message: Some("This video requires login.".into()),
                severity: Severity::Common,
                cause: None,
            }),
        );
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        let events = drain(&mut rig).await;
        assert_eq!(
            events,
            vec![PlayerEvent::Ended(
                id,
                ending(
                    Duration::ZERO,
                    failed(FailReason::Open, "This video requires login.")
                )
            )]
        );
    }

    #[tokio::test]
    async fn an_exception_errors_then_ends_the_track() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        rig.node.emit(event(Event::TrackExceptionEvent {
            guild_id: "7".into(),
            track: echoed(id),
            exception: Exception {
                message: Some("gone".into()),
                severity: Severity::Fault,
                cause: None,
            },
        }));
        rig.node.emit(end(id, EndReason::LoadFailed));
        let kind = failed(FailReason::Open, "gone");
        assert_eq!(
            drain(&mut rig).await,
            vec![
                PlayerEvent::Errored(id, ending(Duration::ZERO, kind.clone())),
                PlayerEvent::Ended(id, ending(Duration::ZERO, kind)),
            ]
        );
    }

    #[tokio::test]
    async fn stop_reports_once_and_the_node_end_is_ignored() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        rig.player.stop(id).await;
        let last = rig.node.updates().pop().expect("a stop");
        assert_eq!(last.track.expect("track").encoded, None);
        rig.node.emit(end(id, EndReason::Stopped));
        assert_eq!(
            drain(&mut rig).await,
            vec![PlayerEvent::Ended(
                id,
                ending(Duration::ZERO, EndKind::Stopped)
            )]
        );
        // Stopping it again, or another track, does nothing.
        rig.player.stop(id).await;
        rig.player.stop(Uuid::new_v4()).await;
        assert!(drain(&mut rig).await.is_empty());
    }

    #[tokio::test]
    async fn a_looping_track_plays_again() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        rig.player.set_looping(true).await;
        rig.node.emit(end(id, EndReason::Finished));
        assert!(drain(&mut rig).await.is_empty());
        let replay = rig.node.updates().pop().expect("a replay");
        assert_eq!(
            replay.track.expect("track").user_data,
            Some(UserData { crack_id: Some(id) })
        );
    }

    #[tokio::test]
    async fn another_tracks_events_are_ignored() {
        let mut rig = rig();
        rig.player.play(request(Uuid::new_v4())).await;
        let stranger = Uuid::new_v4();
        rig.node.emit(event(Event::TrackStartEvent {
            guild_id: "7".into(),
            track: echoed(stranger),
        }));
        rig.node.emit(end(stranger, EndReason::Finished));
        assert!(drain(&mut rig).await.is_empty());
    }

    #[tokio::test]
    async fn a_lost_voice_connection_breaks_off_the_track_and_gives_the_voice_back() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        rig.node.emit(event(Event::WebSocketClosedEvent {
            guild_id: "7".into(),
            code: 4006,
            reason: "Session is no longer valid.".into(),
            by_remote: true,
        }));
        let events = drain(&mut rig).await;
        assert_eq!(events.len(), 2);
        assert!(matches!(
            kind_of(&events[1]),
            ("ended", i, Some(EndKind::Failed { reason: FailReason::BrokeOff, .. })) if i == id
        ));
        assert!(!rig.player.holds_voice());
        assert_eq!(rig.voice.reclaims.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_lost_node_session_breaks_off_the_track() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        rig.node.emit(NodeEvent::SessionLost);
        let events = drain(&mut rig).await;
        assert!(matches!(kind_of(&events[0]), ("errored", i, _) if i == id));
        assert!(matches!(kind_of(&events[1]), ("ended", i, _) if i == id));
    }

    #[tokio::test]
    async fn release_destroys_the_player_and_its_close_is_quiet() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        rig.player.stop(id).await;
        drain(&mut rig).await;
        rig.player.release().await;
        assert!(rig.node.calls().contains(&NodeCall::Destroy));
        assert_eq!(rig.voice.reclaims.load(Ordering::SeqCst), 1);
        rig.node.emit(event(Event::WebSocketClosedEvent {
            guild_id: "7".into(),
            code: 1000,
            reason: String::new(),
            by_remote: false,
        }));
        assert!(drain(&mut rig).await.is_empty());
    }

    #[tokio::test]
    async fn a_prepared_track_is_loaded_once() {
        let rig = rig();
        let id = Uuid::new_v4();
        rig.player.prepare(request(id)).await;
        rig.player.play(request(id)).await;
        let loads = rig
            .node
            .calls()
            .into_iter()
            .filter(|c| matches!(c, NodeCall::Load(_)))
            .count();
        assert_eq!(loads, 1);
    }

    #[tokio::test]
    async fn progress_asks_the_node_and_falls_back_to_the_last_update() {
        let mut rig = rig();
        let id = Uuid::new_v4();
        assert_eq!(rig.player.progress(id).await, None);
        rig.player.play(request(id)).await;
        rig.node.emit(NodeEvent::Update(PlayerState {
            position: 1500,
            connected: true,
        }));
        drain(&mut rig).await;
        let last = rig.player.progress(id).await.expect("progress");
        assert_eq!(last.position, Duration::from_millis(1500));
        assert!((last.volume - 0.5).abs() < f32::EPSILON);
        *rig.node.position.lock().unwrap() = Some(2500);
        let asked = rig.player.progress(id).await.expect("progress");
        assert_eq!(asked.position, Duration::from_millis(2500));
    }

    #[tokio::test]
    async fn seeking_another_track_is_refused() {
        let rig = rig();
        let id = Uuid::new_v4();
        rig.player.play(request(id)).await;
        assert!(rig
            .player
            .seek(Uuid::new_v4(), Duration::from_secs(1))
            .await
            .is_err());
        assert!(rig.player.seek(id, Duration::from_secs(3)).await.is_ok());
        assert_eq!(
            rig.node.updates().pop().expect("a seek").position,
            Some(3000)
        );
    }
}
