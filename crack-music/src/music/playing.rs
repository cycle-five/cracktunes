//! What the rest of the bot may do with a track and hear of a queue: the
//! listener traits, and [`PlayingTrack`], a track as far as anything outside
//! the queue may touch it. The queue's reads are methods of
//! [`GuildQueue`](crate::music::guild_queue::GuildQueue); the plain types
//! they return are in `music::view`.

use crate::music::{
    guild_queue::GuildQueue,
    view::{SignalKind, TrackEnded, TrackGone, TrackSignal, Watch},
};
use serenity::async_trait;
use std::{sync::Arc, time::Duration};

pub use crate::music::songbird_player::{any_track_playing, Guarded};

/// Hears every track that ends in a guild's queue.
#[async_trait]
pub trait QueueListener: Send + Sync + 'static {
    /// The tracks that ended: one at a time from the queue.
    async fn tracks_ended(&self, ended: &[TrackEnded]);

    /// The queue's last loading entry was lost after playback had stopped
    /// into it: the end of the queue is due.
    async fn ran_dry(&self) {}
}

/// Hears the moments of one track it armed itself for.
#[async_trait]
pub trait TrackListener: Send + Sync + 'static {
    async fn signal(&self, signal: &TrackSignal) -> Watch;
}

/// What a [`PlayingTrack`] does: a queue entry's, or a theme's.
#[async_trait]
pub(crate) trait TrackControl: Send + Sync + 'static {
    fn id(&self) -> uuid::Uuid;
    fn watch(&self, on: &[SignalKind], listener: Arc<dyn TrackListener>) -> Result<(), TrackGone>;
    async fn seek(&self, to: Duration) -> Result<(), TrackGone>;
    fn stop(&self) -> Result<(), TrackGone>;
}

/// A queue entry, controlled through its queue.
struct QueueEntryControl {
    queue: Arc<GuildQueue>,
    id: uuid::Uuid,
}

#[async_trait]
impl TrackControl for QueueEntryControl {
    fn id(&self) -> uuid::Uuid {
        self.id
    }

    fn watch(&self, on: &[SignalKind], listener: Arc<dyn TrackListener>) -> Result<(), TrackGone> {
        self.queue.watch(self.id, on, listener)
    }

    async fn seek(&self, to: Duration) -> Result<(), TrackGone> {
        match self.queue.seek(self.id, to, None).await {
            crate::music::view::SeekOutcome::Done => Ok(()),
            crate::music::view::SeekOutcome::Failed | crate::music::view::SeekOutcome::TimedOut => {
                Err(TrackGone(format!("{} could not be sought", self.id)))
            },
        }
    }

    fn stop(&self) -> Result<(), TrackGone> {
        self.queue.stop_entry(self.id)
    }
}

/// A track that is playing or queued, as far as anything outside this module
/// may touch it.
#[derive(Clone)]
pub struct PlayingTrack(Arc<dyn TrackControl>);

impl PlayingTrack {
    pub(crate) fn new(control: Arc<dyn TrackControl>) -> Self {
        Self(control)
    }

    /// The entry `id` of `queue`.
    pub(crate) fn of_queue_entry(queue: Arc<GuildQueue>, id: uuid::Uuid) -> Self {
        Self::new(Arc::new(QueueEntryControl { queue, id }))
    }

    #[must_use]
    pub fn id(&self) -> uuid::Uuid {
        self.0.id()
    }

    /// Arm `listener` for each of `on`.
    ///
    /// [`Watch::Cancel`] stops the listener hearing that kind of signal again.
    /// A listener should not rely on it to stop hearing every signal.
    ///
    /// # Errors
    /// The track has already ended.
    pub fn watch(
        &self,
        on: &[SignalKind],
        listener: Arc<dyn TrackListener>,
    ) -> Result<(), TrackGone> {
        self.0.watch(on, listener)
    }

    /// Seek the track, awaited with no timeout (as /gp and themes do today).
    ///
    /// # Errors
    /// The track is gone, or the seek failed.
    pub async fn seek(&self, to: Duration) -> Result<(), TrackGone> {
        self.0.seek(to).await
    }

    /// Stop the track. Audited nowhere, as today.
    ///
    /// # Errors
    /// The track has already ended.
    pub fn stop(&self) -> Result<(), TrackGone> {
        self.0.stop()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::{
        guild_queue::NewBlock,
        ops::test_support::{fake_player, test_music_data, titled, GUILD},
        player::{FakeCall, PlaySource},
        queue::new_track,
        view::{EndKind, Ending},
    };
    use std::sync::Mutex;

    struct Records(Mutex<Vec<TrackSignal>>);

    #[async_trait]
    impl TrackListener for Records {
        async fn signal(&self, signal: &TrackSignal) -> Watch {
            self.0.lock().unwrap().push(signal.clone());
            Watch::Keep
        }
    }

    /// A queue of two entries on a fake player, with the first as a `PlayingTrack`.
    fn two() -> (crate::music::MusicData, Arc<GuildQueue>, [PlayingTrack; 2]) {
        let data = test_music_data();
        let queue = data.queues.get(GUILD);
        let new: Vec<_> = ["a", "b"]
            .map(|t| {
                new_track(
                    PlaySource::url(format!("https://example.invalid/{t}")),
                    Some(titled(t)),
                    None,
                )
                .into_new_entry()
            })
            .into();
        let entries = queue.push_back(NewBlock::of(&new), new).1;
        let tracks = [0, 1].map(|i| PlayingTrack::of_queue_entry(queue.clone(), entries[i].id));
        (data, queue, tracks)
    }

    #[tokio::test]
    async fn a_queue_entry_reports_its_own_id() {
        let (_data, queue, [a, b]) = two();
        let ids: Vec<_> = queue.entries().iter().map(|e| e.id).collect();
        assert_eq!((a.id(), b.id()), (ids[0], ids[1]));
    }

    #[tokio::test]
    async fn a_watched_entry_hears_its_end() {
        let (data, queue, [a, _]) = two();
        let heard = Arc::new(Records(Mutex::default()));
        a.watch(&[SignalKind::Ended], heard.clone()).unwrap();
        fake_player(&data).finish(a.id(), Duration::from_secs(7));
        queue.settled().await;
        let seen = heard.0.lock().unwrap().clone();
        assert!(
            matches!(
                seen.as_slice(),
                [TrackSignal::Ended(Ending {
                    kind: EndKind::Finished,
                    ..
                })]
            ),
            "{seen:?}"
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test: stopping a track is what is being tested"
    )]
    #[tokio::test]
    async fn watching_an_entry_that_left_is_track_gone() {
        let (_data, queue, [a, b]) = two();
        assert!(b.stop().is_ok());
        queue.settled().await;
        assert!(matches!(
            b.watch(&[SignalKind::Ended], Arc::new(Records(Mutex::default()))),
            Err(TrackGone(_))
        ));
        assert!(b.stop().is_err());
        assert!(a.stop().is_ok(), "the playing entry can be stopped too");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test: stopping a track is what is being tested"
    )]
    #[tokio::test]
    async fn stopping_the_playing_entry_tells_the_player() {
        let (data, queue, [a, _]) = two();
        queue.settled().await;
        a.stop().unwrap();
        queue.settled().await;
        assert!(fake_player(&data).calls().contains(&FakeCall::Stop(a.id())));
    }

    #[tokio::test]
    async fn seeking_an_entry_goes_to_the_player_unbounded() {
        let (data, queue, [a, b]) = two();
        queue.settled().await;
        a.seek(Duration::from_secs(5)).await.unwrap();
        assert!(fake_player(&data)
            .calls()
            .contains(&FakeCall::Seek(a.id(), Duration::from_secs(5))));
        // Only the playing entry can be sought.
        assert!(b.seek(Duration::from_secs(1)).await.is_err());
    }
}
