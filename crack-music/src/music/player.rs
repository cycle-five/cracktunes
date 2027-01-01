//! The interface between the queue and whatever plays a track, and a scripted
//! fake of it for tests.

use crate::music::view::{Ending, TrackGone};
use serenity::{all::GuildId, async_trait};
use std::{sync::Arc, time::Duration};

/// What to play, as plain data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayLink {
    /// An http(s) link for yt-dlp (`crack_types::ytdl_for_url`).
    Url(String),
    /// An http(s) file fetched as it is (a Discord attachment).
    Direct(String),
    /// Search text for yt-dlp's `ytsearch1:`.
    Search(String),
    /// An http(s) link only a Lavalink node can play: songbird could not
    /// resolve it, the node did. The router starts it on the node without a
    /// songbird attempt; it falls back to [`PlayLink::Url`] when the node is
    /// not there to take it. Never given to songbird.
    Lavalink(String),
}

/// An already-resolved input a player may use once instead of the link.
/// Opaque: only the player that understands it downcasts it.
pub struct Warm(Box<dyn std::any::Any + Send>);

impl Warm {
    pub fn new<T: std::any::Any + Send>(inner: T) -> Self {
        Self(Box::new(inner))
    }

    /// The inner value if it is a `T`; otherwise `self` back.
    pub fn take<T: std::any::Any + Send>(self) -> Result<T, Self> {
        match self.0.downcast::<T>() {
            Ok(value) => Ok(*value),
            Err(other) => Err(Self(other)),
        }
    }
}

impl std::fmt::Debug for Warm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Warm(..)")
    }
}

#[derive(Debug)]
pub struct PlaySource {
    pub link: PlayLink,
    pub warm: Option<Warm>,
}

impl PlaySource {
    pub fn url(url: impl Into<String>) -> Self {
        Self {
            link: PlayLink::Url(url.into()),
            warm: None,
        }
    }

    pub fn direct(url: impl Into<String>) -> Self {
        Self {
            link: PlayLink::Direct(url.into()),
            warm: None,
        }
    }

    pub fn search(text: impl Into<String>) -> Self {
        Self {
            link: PlayLink::Search(text.into()),
            warm: None,
        }
    }

    pub fn warmed(link: PlayLink, warm: Warm) -> Self {
        Self {
            link,
            warm: Some(warm),
        }
    }
}

#[derive(Debug)]
pub struct PlayRequest {
    pub id: uuid::Uuid,
    pub link: PlayLink,
    pub warm: Option<Warm>,
    /// The guild's volume, if the queue has been told one.
    pub volume: Option<f32>,
    /// When, on this track's own timeline, to ready whatever is prepared.
    pub preload_at: Option<Duration>,
    /// Where in the song to start, with nothing before it heard; `None`: from
    /// the top.
    pub start_at: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub position: Duration,
    pub play_time: Duration,
    pub volume: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    Playable(uuid::Uuid),
    /// The track errored; an `Ended` with `EndKind::Failed` follows.
    Errored(uuid::Uuid, Ending),
    Ended(uuid::Uuid, Ending),
}

#[async_trait]
pub trait Player: Send + Sync + 'static {
    /// Start `req` now. A prepared track with the same id is used as it is.
    /// A track that cannot start is reported as `Ended` with `EndKind::Failed`.
    async fn play(&self, req: PlayRequest);
    /// Hold `req` as the likely next track, replacing any other prepared one.
    async fn prepare(&self, req: PlayRequest);
    async fn forget_prepared(&self);
    /// Stop track `id`. A track that was played reports exactly one `Ended`.
    async fn stop(&self, id: uuid::Uuid);
    async fn pause(&self);
    async fn resume(&self);
    async fn set_volume(&self, volume: f32);
    async fn set_looping(&self, on: bool);
    /// Not bounded here; the queue applies the limit it wants.
    async fn seek(&self, id: uuid::Uuid, to: Duration) -> Result<(), TrackGone>;
    /// `None`: `id` is not playing, or no answer within `TRACK_INFO_TIMEOUT`.
    async fn progress(&self, id: uuid::Uuid) -> Option<Progress>;
}

/// Makes a guild's player, given where to send its events.
pub type PlayerFactory = Arc<
    dyn Fn(GuildId, tokio::sync::mpsc::UnboundedSender<PlayerEvent>) -> Arc<dyn Player>
        + Send
        + Sync,
>;

#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeCall, FakePlayer, FakePlayers};

#[cfg(any(test, feature = "test-support"))]
mod fake {
    use super::{PlayLink, PlayRequest, Player, PlayerEvent, PlayerFactory, Progress};
    use crate::music::view::{EndKind, Ending, TrackGone};
    use crack_common::failure::FailReason;
    use serenity::{all::GuildId, async_trait};
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::sync::mpsc::UnboundedSender;
    use uuid::Uuid;

    #[derive(Debug, Clone, PartialEq)]
    pub enum FakeCall {
        Play {
            id: Uuid,
            link: PlayLink,
            warm: bool,
            volume: Option<f32>,
            preload_at: Option<Duration>,
            start_at: Option<Duration>,
        },
        Prepare {
            id: Uuid,
        },
        ForgetPrepared,
        Stop(Uuid),
        Pause,
        Resume,
        Volume(f32),
        Looping(bool),
        Seek(Uuid, Duration),
    }

    struct State {
        calls: Vec<FakeCall>,
        auto_end_on_stop: bool,
        progress: Option<Progress>,
        seek_result: Result<(), TrackGone>,
    }

    /// A scripted `Player`: records every command and reports only the events
    /// a test tells it to.
    pub struct FakePlayer {
        events: UnboundedSender<PlayerEvent>,
        state: Mutex<State>,
    }

    impl FakePlayer {
        pub fn new(events: UnboundedSender<PlayerEvent>) -> Arc<Self> {
            Arc::new(Self {
                events,
                state: Mutex::new(State {
                    calls: Vec::new(),
                    auto_end_on_stop: true,
                    progress: None,
                    seek_result: Ok(()),
                }),
            })
        }

        fn state(&self) -> std::sync::MutexGuard<'_, State> {
            self.state.lock().expect("fake player state poisoned")
        }

        fn record(&self, call: FakeCall) {
            self.state().calls.push(call);
        }

        /// Every command received, in order.
        pub fn calls(&self) -> Vec<FakeCall> {
            self.state().calls.clone()
        }

        pub fn clear_calls(&self) {
            self.state().calls.clear();
        }

        /// `stop(id)` sends `Ended(id, Stopped)` by itself (default true).
        pub fn auto_end_on_stop(&self, on: bool) {
            self.state().auto_end_on_stop = on;
        }

        pub fn playable(&self, id: Uuid) {
            self.emit(PlayerEvent::Playable(id));
        }

        pub fn finish(&self, id: Uuid, play_time: Duration) {
            self.emit(PlayerEvent::Ended(
                id,
                Ending {
                    play_time,
                    position: play_time,
                    kind: EndKind::Finished,
                },
            ));
        }

        pub fn fail(&self, id: Uuid, error: &str) {
            let ending = Ending {
                play_time: Duration::ZERO,
                position: Duration::ZERO,
                kind: EndKind::Failed {
                    reason: FailReason::Open,
                    error: error.to_string(),
                },
            };
            self.emit(PlayerEvent::Errored(id, ending.clone()));
            self.emit(PlayerEvent::Ended(id, ending));
        }

        /// Raw: late or duplicate events.
        pub fn emit(&self, event: PlayerEvent) {
            // A dropped receiver means the queue is gone; nothing to tell.
            let _ = self.events.send(event);
        }

        /// The answer for any id.
        pub fn set_progress(&self, progress: Option<Progress>) {
            self.state().progress = progress;
        }

        pub fn set_seek_result(&self, result: Result<(), TrackGone>) {
            self.state().seek_result = result;
        }

        /// A factory that makes one `FakePlayer` per guild and remembers each.
        pub fn factory() -> (PlayerFactory, FakePlayers) {
            let made: Arc<Mutex<HashMap<GuildId, Arc<FakePlayer>>>> = Arc::default();
            let remembered = made.clone();
            let factory: PlayerFactory = Arc::new(move |guild, events| {
                let fake = FakePlayer::new(events);
                made.lock()
                    .expect("fake players poisoned")
                    .insert(guild, fake.clone());
                fake
            });
            (factory, FakePlayers { made: remembered })
        }
    }

    /// The fakes a factory has made.
    #[derive(Clone)]
    pub struct FakePlayers {
        made: Arc<Mutex<HashMap<GuildId, Arc<FakePlayer>>>>,
    }

    impl FakePlayers {
        pub fn of(&self, guild: GuildId) -> Option<Arc<FakePlayer>> {
            self.made
                .lock()
                .expect("fake players poisoned")
                .get(&guild)
                .cloned()
        }
    }

    #[async_trait]
    impl Player for FakePlayer {
        async fn play(&self, req: PlayRequest) {
            self.record(FakeCall::Play {
                id: req.id,
                link: req.link,
                warm: req.warm.is_some(),
                volume: req.volume,
                preload_at: req.preload_at,
                start_at: req.start_at,
            });
        }

        async fn prepare(&self, req: PlayRequest) {
            self.record(FakeCall::Prepare { id: req.id });
        }

        async fn forget_prepared(&self) {
            self.record(FakeCall::ForgetPrepared);
        }

        async fn stop(&self, id: Uuid) {
            let auto = {
                let mut state = self.state();
                state.calls.push(FakeCall::Stop(id));
                state.auto_end_on_stop
            };
            if auto {
                self.emit(PlayerEvent::Ended(
                    id,
                    Ending {
                        play_time: Duration::ZERO,
                        position: Duration::ZERO,
                        kind: EndKind::Stopped,
                    },
                ));
            }
        }

        async fn pause(&self) {
            self.record(FakeCall::Pause);
        }

        async fn resume(&self) {
            self.record(FakeCall::Resume);
        }

        async fn set_volume(&self, volume: f32) {
            self.record(FakeCall::Volume(volume));
        }

        async fn set_looping(&self, on: bool) {
            self.record(FakeCall::Looping(on));
        }

        async fn seek(&self, id: Uuid, to: Duration) -> Result<(), TrackGone> {
            let mut state = self.state();
            state.calls.push(FakeCall::Seek(id, to));
            state.seek_result.clone()
        }

        async fn progress(&self, _id: Uuid) -> Option<Progress> {
            self.state().progress
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::view::EndKind;
    use crack_common::failure::FailReason;
    use uuid::Uuid;

    fn request(id: Uuid) -> PlayRequest {
        PlayRequest {
            id,
            link: PlayLink::Url("https://x/1".into()),
            warm: None,
            volume: None,
            preload_at: None,
            start_at: None,
        }
    }

    #[test]
    fn warm_gives_back_its_value_once() {
        assert_eq!(Warm::new(7u32).take::<u32>().ok(), Some(7));
        assert!(Warm::new(7u32).take::<String>().is_err());
    }

    #[tokio::test]
    async fn the_fake_records_commands_in_order() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let fake = FakePlayer::new(tx);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        fake.play(request(a)).await;
        fake.prepare(request(b)).await;
        fake.pause().await;
        fake.stop(a).await;
        assert_eq!(
            fake.calls(),
            vec![
                FakeCall::Play {
                    id: a,
                    link: PlayLink::Url("https://x/1".into()),
                    warm: false,
                    volume: None,
                    preload_at: None,
                    start_at: None
                },
                FakeCall::Prepare { id: b },
                FakeCall::Pause,
                FakeCall::Stop(a),
            ]
        );
    }

    #[tokio::test]
    async fn the_fake_ends_a_stopped_track_by_itself() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let fake = FakePlayer::new(tx);
        let id = Uuid::new_v4();
        fake.stop(id).await;
        assert_eq!(
            rx.try_recv().ok(),
            Some(PlayerEvent::Ended(
                id,
                Ending {
                    kind: EndKind::Stopped,
                    play_time: Duration::ZERO,
                    position: Duration::ZERO
                }
            ))
        );
        fake.auto_end_on_stop(false);
        fake.stop(id).await;
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_fake_scripts_a_failure() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let fake = FakePlayer::new(tx);
        let id = Uuid::new_v4();
        fake.fail(id, "boom");
        let ending = Ending {
            play_time: Duration::ZERO,
            position: Duration::ZERO,
            kind: EndKind::Failed {
                reason: FailReason::Open,
                error: "boom".into(),
            },
        };
        assert_eq!(
            rx.try_recv().ok(),
            Some(PlayerEvent::Errored(id, ending.clone()))
        );
        assert_eq!(rx.try_recv().ok(), Some(PlayerEvent::Ended(id, ending)));
    }
}
