//! The per-track choice between songbird and Lavalink.
//!
//! [`RoutedPlayer`] is the guild's one [`Player`] as the queue sees it. Each
//! track goes to one of two players by its link and the [`Route`]; the queue
//! never knows which. Moving from songbird to Lavalink lends the voice session
//! to the node; moving back releases it. A YouTube track that songbird could
//! not open because of a login or age gate, even after the residential proxy
//! retries, is played again on Lavalink once.

use super::Route;
use crate::{
    music::{
        player::{PlayLink, PlayRequest, Player, PlayerEvent, Progress},
        view::{EndKind, Ending, TrackGone},
    },
    proxy::gate::is_gate_error,
};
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
struct Routed {
    backend: Backend,
    link: PlayLink,
    volume: Option<f32>,
}

#[derive(Default)]
struct State {
    tracks: HashMap<Uuid, Routed>,
    current: Option<Uuid>,
    /// songbird's `Errored` for a track that may yet be retried on Lavalink.
    held: HashMap<Uuid, Ending>,
    retried: HashSet<Uuid>,
}

/// Whether `url` is a YouTube link.
#[must_use]
pub fn is_youtube(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    matches!(
        host,
        "youtube.com" | "youtu.be" | "music.youtube.com" | "youtube-nocookie.com"
    )
}

impl Route {
    /// Whether this route sends `link` to Lavalink when the node is ready.
    #[must_use]
    pub fn wants_lavalink(self, link: &PlayLink) -> bool {
        match self {
            Self::Off | Self::Fallback => false,
            Self::All => true,
            Self::Youtube => match link {
                PlayLink::Search(_) => true,
                PlayLink::Url(url) => is_youtube(url),
                PlayLink::Direct(_) => false,
            },
        }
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

    fn backend_for(&self, link: &PlayLink) -> Backend {
        if !self.route.wants_lavalink(link) {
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

    /// The link to retry `id` on Lavalink with, if its failure allows it.
    fn retry_link(&self, id: Uuid, ending: &Ending) -> Option<(PlayLink, Option<f32>)> {
        let EndKind::Failed { error, .. } = &ending.kind else {
            return None;
        };
        if self.route == Route::Off || !is_gate_error(error) || !self.lavalink.ready() {
            return None;
        }
        let st = self.st();
        let track = st.tracks.get(&id)?;
        let retriable = st.current == Some(id)
            && track.backend == Backend::Songbird
            && !st.retried.contains(&id)
            && !matches!(track.link, PlayLink::Direct(_));
        retriable.then(|| (track.link.clone(), track.volume))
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
                if let Some((link, volume)) = self.retry_link(id, &ending) {
                    self.retry(id, link, volume).await;
                    return;
                }
                let held = self.st().held.remove(&id);
                if let Some(held) = held {
                    self.send(PlayerEvent::Errored(id, held));
                }
                self.forget(id);
                self.send(PlayerEvent::Ended(id, ending));
            },
            playable @ PlayerEvent::Playable(_) => self.send(playable),
        }
    }

    /// Play `id` again on Lavalink: songbird hit a login or age gate.
    async fn retry(&self, id: Uuid, link: PlayLink, volume: Option<f32>) {
        tracing::info!(%id, "songbird hit a YouTube gate; trying the track on Lavalink");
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
                link,
                warm: None,
                volume,
                preload_at: None,
            })
            .await;
    }
}

#[async_trait]
impl Player for RoutedPlayer {
    async fn play(&self, req: PlayRequest) {
        let backend = self.backend_for(&req.link);
        {
            let mut st = self.st();
            st.tracks.insert(
                req.id,
                Routed {
                    backend,
                    link: req.link.clone(),
                    volume: req.volume,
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

    async fn prepare(&self, req: PlayRequest) {
        let backend = self.backend_for(&req.link);
        self.st().tracks.insert(
            req.id,
            Routed {
                backend,
                link: req.link.clone(),
                volume: req.volume,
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

    #[test]
    fn youtube_links_are_recognised() {
        for url in [
            YT,
            "https://youtu.be/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=x",
            "https://m.youtube.com/watch?v=x",
            "https://www.youtube-nocookie.com/embed/x",
        ] {
            assert!(is_youtube(url), "{url}");
        }
        for url in [
            "https://soundcloud.com/a/b",
            "https://notyoutube.com/watch",
            "https://youtube.com.evil.example/watch",
            "not a url",
        ] {
            assert!(!is_youtube(url), "{url}");
        }
    }

    #[test]
    fn routes_choose_by_link() {
        let yt = PlayLink::Url(YT.into());
        let search = PlayLink::Search("song".into());
        let file = PlayLink::Direct("https://cdn.discordapp.com/a.mp3".into());
        let other = PlayLink::Url("https://soundcloud.com/a/b".into());
        assert!(Route::Youtube.wants_lavalink(&yt));
        assert!(Route::Youtube.wants_lavalink(&search));
        assert!(!Route::Youtube.wants_lavalink(&file));
        assert!(!Route::Youtube.wants_lavalink(&other));
        assert!(Route::All.wants_lavalink(&file));
        for link in [&yt, &search, &file, &other] {
            assert!(!Route::Fallback.wants_lavalink(link));
            assert!(!Route::Off.wants_lavalink(link));
        }
    }

    #[tokio::test]
    async fn a_youtube_track_plays_on_lavalink_and_a_file_on_songbird() {
        let mut rig = rig(Route::Youtube, true);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        rig.router.play(request(a, PlayLink::Url(YT.into()))).await;
        assert_eq!(played(&rig.lavalink.inner), vec![a]);
        assert!(played(&rig.songbird).is_empty());
        // The queue stops it, then plays a file: the voice goes back first.
        rig.router.stop(a).await;
        assert_eq!(rig.lavalink.inner.calls().last(), Some(&FakeCall::Stop(a)));
        rig.router
            .play(request(
                b,
                PlayLink::Direct("https://cdn.discordapp.com/a.mp3".into()),
            ))
            .await;
        assert_eq!(rig.lavalink.releases.load(Ordering::SeqCst), 1);
        assert_eq!(played(&rig.songbird), vec![b]);
        // The stop's end reaches the queue.
        let events = drain(&mut rig).await;
        assert!(matches!(&events[..], [PlayerEvent::Ended(id, _)] if *id == a));
    }

    #[tokio::test]
    async fn a_node_that_is_down_leaves_everything_to_songbird() {
        let rig = rig(Route::All, false);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
        assert_eq!(played(&rig.songbird), vec![id]);
        assert!(played(&rig.lavalink.inner).is_empty());
    }

    #[tokio::test]
    async fn a_gated_songbird_track_is_retried_on_lavalink_once() {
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
    async fn other_songbird_failures_pass_through() {
        let mut rig = rig(Route::Fallback, true);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
        rig.songbird.fail(id, "HTTP Error 404: Not Found");
        assert_eq!(drain(&mut rig).await.len(), 2);
        assert!(played(&rig.lavalink.inner).is_empty());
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
    async fn songbird_does_not_prepare_under_a_lent_voice() {
        let rig = rig(Route::Youtube, true);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        rig.router.play(request(a, PlayLink::Url(YT.into()))).await;
        rig.router
            .prepare(request(
                b,
                PlayLink::Direct("https://cdn.discordapp.com/a.mp3".into()),
            ))
            .await;
        assert!(!rig
            .songbird
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Prepare { .. })));
    }

    #[tokio::test]
    async fn controls_follow_the_current_track() {
        let rig = rig(Route::Youtube, true);
        let id = Uuid::new_v4();
        rig.router.play(request(id, PlayLink::Url(YT.into()))).await;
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
}
