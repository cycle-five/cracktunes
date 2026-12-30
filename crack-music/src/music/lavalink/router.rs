//! The per-track choice between songbird and Lavalink.
//!
//! [`RoutedPlayer`] is the guild's one [`Player`] as the queue sees it; the
//! queue never knows which backend plays a track. Under the default
//! [`Route::Fallback`], songbird plays every track. A track that songbird
//! could not start (it failed before it ever played, after songbird's own
//! residential proxy retries) is played again on Lavalink, once, under the
//! same queue entry. The next track goes back to songbird. A track that broke
//! off after it started is never moved: no backend switch mid-track.
//! Moving to Lavalink lends the voice session to the node; moving back
//! releases it.

use super::Route;
use crate::music::{
    player::{PlayLink, PlayRequest, Player, PlayerEvent, Progress},
    view::{EndKind, Ending, TrackGone},
};
use crack_common::failure::FailReason;
use serenity::async_trait;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use uuid::Uuid;

/// The Lavalink side, as the router needs it.
#[async_trait]
pub trait Borrower: Player {
    /// The node can take a track now.
    fn ready(&self) -> bool;
    /// The node holds the guild's voice session.
    fn holds_voice(&self) -> bool;
    /// Give the voice session back to songbird.
    async fn release(&self);
}

#[async_trait]
impl Borrower for super::player::LavalinkPlayer {
    fn ready(&self) -> bool {
        super::player::LavalinkPlayer::ready(self)
    }

    fn holds_voice(&self) -> bool {
        super::player::LavalinkPlayer::holds_voice(self)
    }

    async fn release(&self) {
        super::player::LavalinkPlayer::release(self).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Songbird,
    Lavalink,
}

/// A track the router has sent somewhere.
#[derive(Clone)]
struct Routed {
    backend: Backend,
    link: PlayLink,
    volume: Option<f32>,
    start_at: Option<Duration>,
}

#[derive(Default)]
struct State {
    tracks: HashMap<Uuid, Routed>,
    current: Option<Uuid>,
    /// songbird's `Errored` for a track that may yet be retried on Lavalink.
    held: HashMap<Uuid, Ending>,
    retried: HashSet<Uuid>,
    /// Tracks songbird reported playable: they never move to Lavalink.
    started: HashSet<Uuid>,
}

impl Route {
    /// Whether this route starts tracks on Lavalink when the node is ready.
    #[must_use]
    pub fn wants_lavalink(self) -> bool {
        matches!(self, Self::All)
    }
}

/// A guild's player that plays each track on songbird or on Lavalink.
pub struct RoutedPlayer {
    route: Route,
    songbird: Arc<dyn Player>,
    lavalink: Arc<dyn Borrower>,
    events: UnboundedSender<PlayerEvent>,
    state: Mutex<State>,
}

impl RoutedPlayer {
    /// The router over the two players the factories make, each given the
    /// sender it reports to.
    pub fn new(
        route: Route,
        songbird: impl FnOnce(UnboundedSender<PlayerEvent>) -> Arc<dyn Player>,
        lavalink: impl FnOnce(UnboundedSender<PlayerEvent>) -> Arc<dyn Borrower>,
        events: UnboundedSender<PlayerEvent>,
    ) -> Arc<Self> {
        let (songbird_tx, mut songbird_rx) = unbounded_channel();
        let (lavalink_tx, mut lavalink_rx) = unbounded_channel();
        let router = Arc::new(Self {
            route,
            songbird: songbird(songbird_tx),
            lavalink: lavalink(lavalink_tx),
            events,
            state: Mutex::new(State::default()),
        });
        let weak: Weak<Self> = Arc::downgrade(&router);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(event) = songbird_rx.recv() => {
                        let Some(router) = weak.upgrade() else { return };
                        router.on_songbird(event).await;
                    }
                    Some(event) = lavalink_rx.recv() => {
                        let Some(router) = weak.upgrade() else { return };
                        router.on_lavalink(event);
                    }
                    else => return,
                }
            }
        });
        router
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn send(&self, event: PlayerEvent) {
        let _ = self.events.send(event);
    }

    /// Where a track starts, and the link to start it with. A
    /// [`PlayLink::Lavalink`] track goes to the node whatever the route (the
    /// resolvers already failed it), as `Route::All` sends every track; when
    /// the node cannot take it, it is an ordinary link for songbird.
    fn place(&self, link: PlayLink) -> (Backend, PlayLink) {
        match link {
            PlayLink::Lavalink(url) if self.route != Route::Off && self.lavalink.ready() => {
                (Backend::Lavalink, PlayLink::Lavalink(url))
            },
            PlayLink::Lavalink(url) => {
                tracing::warn!("the Lavalink node cannot take the track; playing on songbird");
                (Backend::Songbird, PlayLink::Url(url))
            },
            link => (self.backend_for(), link),
        }
    }

    fn backend_for(&self) -> Backend {
        if !self.route.wants_lavalink() {
            return Backend::Songbird;
        }
        if self.lavalink.ready() {
            Backend::Lavalink
        } else {
            tracing::warn!("the Lavalink node is not connected; playing on songbird");
            Backend::Songbird
        }
    }

    fn backend_of(&self, id: Uuid) -> Option<Backend> {
        self.st().tracks.get(&id).map(|t| t.backend)
    }

    fn current_backend(&self) -> Option<Backend> {
        let st = self.st();
        st.current
            .and_then(|id| st.tracks.get(&id))
            .map(|t| t.backend)
    }

    fn forget(&self, id: Uuid) {
        let mut st = self.st();
        st.tracks.remove(&id);
        st.held.remove(&id);
        st.retried.remove(&id);
        st.started.remove(&id);
        if st.current == Some(id) {
            st.current = None;
        }
    }

    fn on_lavalink(&self, event: PlayerEvent) {
        if let PlayerEvent::Ended(id, _) = &event {
            self.forget(*id);
        }
        self.send(event);
    }

    /// The link to retry `id` on Lavalink with, if its failure allows it:
    /// songbird could not start the current track (it never played), the
    /// track is not a Discord attachment, and it has not been retried.
    fn retry_link(&self, id: Uuid, ending: &Ending) -> Option<Routed> {
        let EndKind::Failed { reason, .. } = &ending.kind else {
            return None;
        };
        let before_start = matches!(reason, FailReason::Open | FailReason::Format);
        if self.route == Route::Off || !before_start || !self.lavalink.ready() {
            return None;
        }
        let st = self.st();
        let track = st.tracks.get(&id)?;
        let retriable = st.current == Some(id)
            && track.backend == Backend::Songbird
            && !st.started.contains(&id)
            && !st.retried.contains(&id)
            && !matches!(track.link, PlayLink::Direct(_));
        retriable.then(|| track.clone())
    }

    async fn on_songbird(&self, event: PlayerEvent) {
        match event {
            PlayerEvent::Errored(id, ending) => {
                if self.retry_link(id, &ending).is_some() {
                    self.st().held.insert(id, ending);
                } else {
                    self.send(PlayerEvent::Errored(id, ending));
                }
            },
            PlayerEvent::Ended(id, ending) => {
                if let Some(track) = self.retry_link(id, &ending) {
                    self.retry(id, track).await;
                    return;
                }
                let held = self.st().held.remove(&id);
                if let Some(held) = held {
                    self.send(PlayerEvent::Errored(id, held));
                }
                self.forget(id);
                self.send(PlayerEvent::Ended(id, ending));
            },
            PlayerEvent::Playable(id) => {
                self.st().started.insert(id);
                self.send(PlayerEvent::Playable(id));
            },
        }
    }

    /// Play `id` again on Lavalink: songbird could not start it.
    async fn retry(&self, id: Uuid, track: Routed) {
        tracing::info!(%id, "songbird could not start the track; trying it on Lavalink");
        {
            let mut st = self.st();
            st.held.remove(&id);
            st.retried.insert(id);
            if let Some(track) = st.tracks.get_mut(&id) {
                track.backend = Backend::Lavalink;
            }
        }
        // Nothing of songbird's may play under the lent session.
        self.songbird.forget_prepared().await;
        self.lavalink
            .play(PlayRequest {
                id,
                link: track.link,
                warm: None,
                volume: track.volume,
                preload_at: None,
                start_at: track.start_at,
            })
            .await;
    }
}

#[async_trait]
impl Player for RoutedPlayer {
    async fn play(&self, mut req: PlayRequest) {
        let (backend, link) = self.place(req.link.clone());
        req.link = link;
        {
            let mut st = self.st();
            st.tracks.insert(
                req.id,
                Routed {
                    backend,
                    link: req.link.clone(),
                    volume: req.volume,
                    start_at: req.start_at,
                },
            );
            st.current = Some(req.id);
        }
        match backend {
            Backend::Lavalink => {
                // Nothing of songbird's may play under the lent session.
                self.songbird.forget_prepared().await;
                self.lavalink.play(req).await;
            },
            Backend::Songbird => {
                if self.lavalink.holds_voice() {
                    self.lavalink.forget_prepared().await;
                    self.lavalink.release().await;
                }
                self.songbird.play(req).await;
            },
        }
    }

    async fn prepare(&self, mut req: PlayRequest) {
        let (backend, link) = self.place(req.link.clone());
        req.link = link;
        self.st().tracks.insert(
            req.id,
            Routed {
                backend,
                link: req.link.clone(),
                volume: req.volume,
                start_at: req.start_at,
            },
        );
        match backend {
            Backend::Lavalink => {
                self.songbird.forget_prepared().await;
                self.lavalink.prepare(req).await;
            },
            Backend::Songbird => {
                self.lavalink.forget_prepared().await;
                // songbird cannot ready a track while Lavalink holds the
                // voice; it builds it when it is played instead.
                if !self.lavalink.holds_voice() {
                    self.songbird.prepare(req).await;
                }
            },
        }
    }

    async fn forget_prepared(&self) {
        self.songbird.forget_prepared().await;
        self.lavalink.forget_prepared().await;
    }

    async fn stop(&self, id: Uuid) {
        match self.backend_of(id) {
            Some(Backend::Songbird) => self.songbird.stop(id).await,
            Some(Backend::Lavalink) => self.lavalink.stop(id).await,
            None => {
                self.songbird.stop(id).await;
                self.lavalink.stop(id).await;
            },
        }
    }

    async fn pause(&self) {
        match self.current_backend() {
            Some(Backend::Songbird) => self.songbird.pause().await,
            Some(Backend::Lavalink) => self.lavalink.pause().await,
            None => tracing::debug!("pause: nothing is playing"),
        }
    }

    async fn resume(&self) {
        match self.current_backend() {
            Some(Backend::Songbird) => self.songbird.resume().await,
            Some(Backend::Lavalink) => self.lavalink.resume().await,
            None => tracing::debug!("resume: nothing is playing"),
        }
    }

    async fn set_volume(&self, volume: f32) {
        {
            let mut st = self.st();
            if let Some(id) = st.current {
                if let Some(track) = st.tracks.get_mut(&id) {
                    track.volume = Some(volume);
                }
            }
        }
        // Both: the next track may play on either.
        self.songbird.set_volume(volume).await;
        self.lavalink.set_volume(volume).await;
    }

    async fn set_looping(&self, on: bool) {
        self.songbird.set_looping(on).await;
        self.lavalink.set_looping(on).await;
    }

    async fn seek(&self, id: Uuid, to: Duration) -> Result<(), TrackGone> {
        match self.backend_of(id) {
            Some(Backend::Songbird) => self.songbird.seek(id, to).await,
            Some(Backend::Lavalink) => self.lavalink.seek(id, to).await,
            None => Err(TrackGone("the track is not held by the player".to_owned())),
        }
    }

    async fn progress(&self, id: Uuid) -> Option<Progress> {
        match self.backend_of(id)? {
            Backend::Songbird => self.songbird.progress(id).await,
            Backend::Lavalink => self.lavalink.progress(id).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::player::{FakeCall, FakePlayer};
    use crack_common::failure::FailReason;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::mpsc::UnboundedReceiver;

    const YT: &str = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    const GATE: &str = "ERROR: [youtube] dQw4w9WgXcQ: Sign in to confirm your age";

    /// The Lavalink side: a fake player that can hold the voice.
    struct FakeLavalink {
        inner: Arc<FakePlayer>,
        ready: AtomicBool,
        holds: AtomicBool,
        releases: AtomicUsize,
    }

    #[async_trait]
    impl Player for FakeLavalink {
        async fn play(&self, req: PlayRequest) {
            self.holds.store(true, Ordering::SeqCst);
            self.inner.play(req).await;
        }
        async fn prepare(&self, req: PlayRequest) {
            self.inner.prepare(req).await;
        }
        async fn forget_prepared(&self) {
            self.inner.forget_prepared().await;
        }
        async fn stop(&self, id: Uuid) {
            self.inner.stop(id).await;
        }
        async fn pause(&self) {
            self.inner.pause().await;
        }
        async fn resume(&self) {
            self.inner.resume().await;
        }
        async fn set_volume(&self, volume: f32) {
            self.inner.set_volume(volume).await;
        }
        async fn set_looping(&self, on: bool) {
            self.inner.set_looping(on).await;
        }
        async fn seek(&self, id: Uuid, to: Duration) -> Result<(), TrackGone> {
            self.inner.seek(id, to).await
        }
        async fn progress(&self, id: Uuid) -> Option<Progress> {
            self.inner.progress(id).await
        }
    }

    #[async_trait]
    impl Borrower for FakeLavalink {
        fn ready(&self) -> bool {
            self.ready.load(Ordering::SeqCst)
        }
        fn holds_voice(&self) -> bool {
            self.holds.load(Ordering::SeqCst)
        }
        async fn release(&self) {
            self.holds.store(false, Ordering::SeqCst);
            self.releases.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Rig {
        router: Arc<RoutedPlayer>,
        songbird: Arc<FakePlayer>,
        lavalink: Arc<FakeLavalink>,
        events: UnboundedReceiver<PlayerEvent>,
    }

    fn rig(route: Route, ready: bool) -> Rig {
        let (tx, events) = unbounded_channel();
        let songbird: Arc<Mutex<Option<Arc<FakePlayer>>>> = Arc::default();
        let lavalink: Arc<Mutex<Option<Arc<FakeLavalink>>>> = Arc::default();
        let (sb, ll) = (songbird.clone(), lavalink.clone());
        let router = RoutedPlayer::new(
            route,
            move |tx| {
                let player = FakePlayer::new(tx);
                *sb.lock().unwrap() = Some(player.clone());
                player as Arc<dyn Player>
            },
            move |tx| {
                let player = Arc::new(FakeLavalink {
                    inner: FakePlayer::new(tx),
                    ready: AtomicBool::new(ready),
                    holds: AtomicBool::new(false),
                    releases: AtomicUsize::new(0),
                });
                *ll.lock().unwrap() = Some(player.clone());
                player as Arc<dyn Borrower>
            },
            tx,
        );
        let songbird = songbird.lock().unwrap().take().expect("songbird made");
        let lavalink = lavalink.lock().unwrap().take().expect("lavalink made");
        Rig {
            router,
            songbird,
            lavalink,
            events,
        }
    }

    fn request(id: Uuid, link: PlayLink) -> PlayRequest {
        PlayRequest {
            id,
            link,
            warm: None,
            volume: Some(0.8),
            preload_at: None,
            start_at: None,
        }
    }

    fn played(player: &FakePlayer) -> Vec<Uuid> {
        player
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                FakeCall::Play { id, .. } => Some(id),
                _ => None,
            })
            .collect()
    }

    async fn drain(rig: &mut Rig) -> Vec<PlayerEvent> {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut out = Vec::new();
        while let Ok(event) = rig.events.try_recv() {
            out.push(event);
        }
        out
    }

    fn broke_off(player: &FakePlayer, id: Uuid) {
        let ending = Ending {
            play_time: Duration::from_secs(30),
            position: Duration::from_secs(30),
            kind: EndKind::Failed {
                reason: FailReason::BrokeOff,
                error: "connection reset".to_owned(),
            },
        };
        player.emit(PlayerEvent::Errored(id, ending.clone()));
        player.emit(PlayerEvent::Ended(id, ending));
    }

    #[test]
    fn only_route_all_starts_tracks_on_lavalink() {
        assert!(Route::All.wants_lavalink());
        assert!(!Route::Fallback.wants_lavalink());
        assert!(!Route::Off.wants_lavalink());
        assert_eq!(Route::default(), Route::Fallback);
    }

    #[tokio::test]
    async fn songbird_plays_youtube_by_default_even_with_the_node_up() {
        let mut rig = rig(Route::Fallback, true);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        rig.router.play(request(a, PlayLink::Url(YT.into()))).await;
        rig.router
            .play(request(b, PlayLink::Search("song".into())))
            .await;
        assert_eq!(played(&rig.songbird), vec![a, b]);
        assert!(played(&rig.lavalink.inner).is_empty());
        rig.songbird.playable(b);
        rig.songbird.finish(b, Duration::from_secs(3));
        assert_eq!(drain(&mut rig).await.len(), 2);
    }

    #[tokio::test]
    async fn a_track_songbird_cannot_start_is_retried_on_lavalink_once() {
        let mut rig = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
        assert_eq!(played(&rig.songbird), vec![id]);
        rig.songbird.fail(id, GATE);
        // Neither the error nor the end reaches the queue: Lavalink plays it.
        assert!(drain(&mut rig).await.is_empty());
        assert_eq!(played(&rig.lavalink.inner), vec![id]);
        // If Lavalink fails it too, that failure is the queue's.
        rig.lavalink.inner.fail(id, GATE);
        let events = drain(&mut rig).await;
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[1], PlayerEvent::Ended(i, e)
            if *i == id && matches!(e.kind, EndKind::Failed { reason: FailReason::Open, .. })));
    }

    #[tokio::test]
    async fn any_failure_to_start_falls_back_not_only_gates() {
        let mut rig = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        rig.router
            .play(request(id, PlayLink::Search("song".into())))
            .await;
        rig.songbird.fail(id, "HTTP Error 403: Forbidden");
        assert!(drain(&mut rig).await.is_empty());
        assert_eq!(played(&rig.lavalink.inner), vec![id]);
    }

    #[tokio::test]
    async fn after_a_retry_the_next_track_is_songbird_again() {
        let mut rig = rig(Route::Fallback, true);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        rig.router.play(request(a, PlayLink::Url(YT.into()))).await;
        rig.songbird.fail(a, GATE);
        assert!(drain(&mut rig).await.is_empty());
        assert!(rig.lavalink.holds_voice());
        rig.lavalink.inner.playable(a);
        rig.lavalink.inner.finish(a, Duration::from_secs(200));
        let events = drain(&mut rig).await;
        assert!(
            matches!(&events[..], [PlayerEvent::Playable(_), PlayerEvent::Ended(i, _)] if *i == a)
        );
        // The queue plays the next one: the voice goes back to songbird.
        rig.router.play(request(b, PlayLink::Url(YT.into()))).await;
        assert_eq!(rig.lavalink.releases.load(Ordering::SeqCst), 1);
        assert_eq!(played(&rig.songbird), vec![a, b]);
        assert_eq!(played(&rig.lavalink.inner), vec![a]);
    }

    #[tokio::test]
    async fn a_track_that_broke_off_mid_play_is_not_moved() {
        let mut rig = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
        rig.songbird.playable(id);
        broke_off(&rig.songbird, id);
        assert_eq!(drain(&mut rig).await.len(), 3);
        assert!(played(&rig.lavalink.inner).is_empty());
    }

    #[tokio::test]
    async fn a_started_track_that_then_fails_to_open_is_not_moved() {
        // An open failure after playable (a loop's replay, say) is mid-track.
        let mut rig = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
        rig.songbird.playable(id);
        rig.songbird.fail(id, GATE);
        assert_eq!(drain(&mut rig).await.len(), 3);
        assert!(played(&rig.lavalink.inner).is_empty());
    }

    #[tokio::test]
    async fn attachments_and_a_down_node_do_not_fall_back() {
        let mut up = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        up.router
            .play(request(
                id,
                PlayLink::Direct("https://cdn.discordapp.com/a.mp3".into()),
            ))
            .await;
        up.songbird.fail(id, "HTTP Error 404: Not Found");
        assert_eq!(drain(&mut up).await.len(), 2);

        let mut down = rig(Route::Fallback, false);
        let id = Uuid::new_v4();
        down.router
            .play(request(id, PlayLink::Url(YT.into())))
            .await;
        down.songbird.fail(id, GATE);
        assert_eq!(drain(&mut down).await.len(), 2);
        assert!(played(&down.lavalink.inner).is_empty());
        assert!(played(&up.lavalink.inner).is_empty());
    }

    #[tokio::test]
    async fn route_off_never_retries() {
        let mut rig = rig(Route::Off, true);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
        rig.songbird.fail(id, GATE);
        assert_eq!(drain(&mut rig).await.len(), 2);
        assert!(played(&rig.lavalink.inner).is_empty());
    }

    #[tokio::test]
    async fn route_all_plays_on_lavalink_and_a_down_node_leaves_it_to_songbird() {
        let up = rig(Route::All, true);
        let id = Uuid::new_v4();
        up.router.play(request(id, PlayLink::Url(YT.into()))).await;
        assert_eq!(played(&up.lavalink.inner), vec![id]);
        assert!(played(&up.songbird).is_empty());

        let down = rig(Route::All, false);
        let id = Uuid::new_v4();
        down.router
            .play(request(id, PlayLink::Url(YT.into())))
            .await;
        assert_eq!(played(&down.songbird), vec![id]);
        assert!(played(&down.lavalink.inner).is_empty());
    }

    #[tokio::test]
    async fn songbird_does_not_prepare_under_a_lent_voice() {
        let mut rig = rig(Route::Fallback, true);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        rig.router.play(request(a, PlayLink::Url(YT.into()))).await;
        rig.songbird.fail(a, GATE);
        assert!(drain(&mut rig).await.is_empty());
        rig.songbird.clear_calls();
        rig.router
            .prepare(request(b, PlayLink::Url(YT.into())))
            .await;
        assert!(!rig
            .songbird
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Prepare { .. })));
    }

    #[tokio::test]
    async fn a_lavalink_link_starts_on_the_node_without_a_songbird_attempt() {
        let mut rig = rig(Route::Fallback, true);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        rig.router
            .play(request(a, PlayLink::Lavalink(YT.into())))
            .await;
        assert_eq!(played(&rig.lavalink.inner), vec![a]);
        assert!(played(&rig.songbird).is_empty());
        // It is one queue entry: its end is the queue's, and a failure on the
        // node is not retried anywhere.
        rig.lavalink.inner.fail(a, GATE);
        let events = drain(&mut rig).await;
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[1], PlayerEvent::Ended(i, _) if *i == a));
        assert!(played(&rig.songbird).is_empty());
        // The next track goes back to songbird, which takes the voice back.
        rig.router.play(request(b, PlayLink::Url(YT.into()))).await;
        assert_eq!(rig.lavalink.releases.load(Ordering::SeqCst), 1);
        assert_eq!(played(&rig.songbird), vec![b]);
    }

    #[tokio::test]
    async fn a_lavalink_link_is_prepared_on_the_node_too() {
        let rig = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        rig.router
            .prepare(request(id, PlayLink::Lavalink(YT.into())))
            .await;
        assert!(rig
            .lavalink
            .inner
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Prepare { .. })));
        assert!(!rig
            .songbird
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Prepare { .. })));
    }

    #[tokio::test]
    async fn a_lavalink_link_without_a_node_is_a_plain_link_for_songbird() {
        let down = rig(Route::Fallback, false);
        let id = Uuid::new_v4();
        down.router
            .play(request(id, PlayLink::Lavalink(YT.into())))
            .await;
        assert_eq!(played(&down.songbird), vec![id]);
        assert!(played(&down.lavalink.inner).is_empty());
        let played_link = down.songbird.calls().into_iter().find_map(|c| match c {
            FakeCall::Play { link, .. } => Some(link),
            _ => None,
        });
        assert_eq!(played_link, Some(PlayLink::Url(YT.into())));

        let off = rig(Route::Off, true);
        let id = Uuid::new_v4();
        off.router
            .play(request(id, PlayLink::Lavalink(YT.into())))
            .await;
        assert_eq!(played(&off.songbird), vec![id]);
        assert!(played(&off.lavalink.inner).is_empty());
    }

    #[tokio::test]
    async fn controls_follow_the_current_track() {
        let mut rig = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
        rig.songbird.fail(id, GATE);
        assert!(drain(&mut rig).await.is_empty());
        rig.songbird.clear_calls();
        rig.router.pause().await;
        rig.router.resume().await;
        assert!(rig.lavalink.inner.calls().contains(&FakeCall::Pause));
        assert!(!rig.songbird.calls().contains(&FakeCall::Pause));
        let _ = rig.router.seek(id, Duration::from_secs(2)).await;
        assert!(rig
            .lavalink
            .inner
            .calls()
            .contains(&FakeCall::Seek(id, Duration::from_secs(2))));
        assert!(rig
            .router
            .seek(Uuid::new_v4(), Duration::ZERO)
            .await
            .is_err());
    }

    fn starts(player: &FakePlayer) -> Vec<Option<Duration>> {
        player
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                FakeCall::Play { start_at, .. } => Some(start_at),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn whoever_plays_is_told_where_to_start() {
        let at = Some(Duration::from_secs(60));
        let started = |id, link| PlayRequest {
            start_at: at,
            ..request(id, link)
        };
        // songbird cannot start it, so Lavalink takes over.
        let mut r = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        r.router.play(started(id, PlayLink::Url(YT.into()))).await;
        r.songbird.fail(id, GATE);
        drain(&mut r).await;
        assert_eq!(starts(&r.songbird), [at]);
        assert_eq!(starts(&r.lavalink.inner), [at]);
        // The node's own link, with no node: songbird takes over.
        let r = rig(Route::Fallback, false);
        r.router
            .play(started(Uuid::new_v4(), PlayLink::Lavalink(YT.into())))
            .await;
        assert_eq!(starts(&r.songbird), [at]);
    }
}
