//! The one place a user-initiated playback or queue change is orchestrated.
//! Slash commands, the dashboard and (next) the embed buttons are surfaces
//! over it: they build an [`OpCx`], call an op, render its outcome and settle.
//! Spec: docs/superpowers/specs/2026-10-04-ops-layer-and-dashboard-controls-design.md

mod add;
pub use add::{add, Added, At};
mod edit;
#[cfg(test)]
pub(crate) use edit::move_on;
pub(crate) use edit::shuffle_on;
pub use edit::{
    clear, move_track, remove, remove_on, removed_embed, shuffle, Cleared, Moved, Removed, Shuffled,
};
mod end;
pub use end::{leave, stop, Left, Stopped};
mod playback;
mod reserve;
pub(crate) use playback::resume_on;
pub use playback::{
    pause, pause_on, repeat, repeat_on, resume, seek, set_mode, volume, volume_now, Paused, Repeat,
    Resumed, Sought, VolumeNow, VolumeSet, SEEK_TIMEOUT, TRACK_INFO_TIMEOUT,
};
pub(crate) use reserve::add_at;
pub use reserve::{fail, fill, reserve, reserve_many, Filled};
mod skip;
pub(crate) use skip::skip_on;
pub use skip::{skip, voteskip, Skipped, Vote};
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use crate::music::{audit::Actor, MusicData, PlaybackOwner, QueueGuard};
use crack_common::transport::DiscordTransport;
use crack_common::{
    errors::CrackedError,
    messages::{
        FAIL_LOOP, FAIL_PAUSE, FAIL_SEEK_OP, FAIL_SEEK_TIMED_OUT, FAIL_SKIP, OP_TRACK_ABSENT,
        OP_TRACK_PLAYING, OP_TRACK_STALE,
    },
};
use serenity::all::{Cache, GenericChannelId, GuildId, Http, MessageId, UserId};
use std::sync::Arc;

/// Who is acting, and where.
#[derive(Clone)]
pub struct OpCx {
    pub data: MusicData,
    pub http: Arc<Http>,
    pub cache: Arc<Cache>,
    pub guild_id: GuildId,
    pub actor: Actor,
}

impl OpCx {
    pub fn transport(&self) -> DiscordTransport {
        DiscordTransport {
            http: self.http.clone(),
            cache: self.cache.clone(),
        }
    }
}

/// What songbird refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Pause,
    Resume,
    Loop,
    Skip,
}

/// Why an op did nothing.
#[derive(Debug)]
pub enum OpRefused {
    NotConnected,
    NothingPlaying,
    QueueEmpty,
    GameInProgress,
    /// No track with that id is queued (it finished, or was removed).
    Absent,
    /// That id is the playing track; only upcoming tracks move or are removed.
    NowPlaying,
    /// Skip's `expect` is no longer the current track.
    Stale,
    /// The track is part of a locked image. `owner`: whose it is; `name`:
    /// theirs, when the surface knows it.
    Locked {
        owner: Option<UserId>,
        name: Option<String>,
    },
    OutOfRange {
        what: &'static str,
        got: usize,
        min: usize,
        max: usize,
    },
    /// The member got no turn to add on; the error says why.
    NotEntered(CrackedError),
    /// A bad argument, with the words the command always used.
    Invalid(&'static str),
    Failed(Failure),
    /// The player did not take the seek; the text says why.
    SeekFailed(String),
    /// The driver did not confirm the seek within [`SEEK_TIMEOUT`].
    SeekTimedOut,
    /// Leaving voice failed for a reason other than there being no call.
    LeaveFailed(songbird::error::JoinError),
}

impl From<OpRefused> for CrackedError {
    fn from(r: OpRefused) -> Self {
        match r {
            OpRefused::NotConnected => CrackedError::NotConnected,
            OpRefused::NothingPlaying => CrackedError::NothingPlaying,
            OpRefused::QueueEmpty => CrackedError::QueueEmpty,
            OpRefused::GameInProgress => CrackedError::GameInProgress,
            OpRefused::Absent => CrackedError::Other(OP_TRACK_ABSENT),
            OpRefused::NowPlaying => CrackedError::Other(OP_TRACK_PLAYING),
            OpRefused::Stale => CrackedError::Other(OP_TRACK_STALE),
            OpRefused::Locked { name, .. } => CrackedError::QueueLocked { owner: name },
            OpRefused::OutOfRange {
                what,
                got,
                min,
                max,
            } => CrackedError::NotInRange(what, got as isize, min as isize, max as isize),
            OpRefused::NotEntered(e) => e,
            OpRefused::Invalid(s) => CrackedError::Other(s),
            OpRefused::Failed(Failure::Pause) => CrackedError::Other(FAIL_PAUSE),
            OpRefused::Failed(Failure::Resume) => CrackedError::FailedResume,
            OpRefused::Failed(Failure::Loop) => CrackedError::Other(FAIL_LOOP),
            OpRefused::Failed(Failure::Skip) => CrackedError::Other(FAIL_SKIP),
            OpRefused::SeekFailed(_) => CrackedError::Other(FAIL_SEEK_OP),
            OpRefused::SeekTimedOut => CrackedError::Other(FAIL_SEEK_TIMED_OUT),
            OpRefused::LeaveFailed(e) => e.into(),
        }
    }
}

/// Which tracks an op means. Not every op takes every form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Index(usize),
    Range(usize, usize),
    Id(uuid::Uuid),
}

/// What Discord needs refreshed after an op. Decided by the op's effect,
/// never by the surface (spec §1 "Settling"). Not `Copy`: a settle is owed
/// once, and copying one is how it would be owed twice or silently dropped.
#[must_use = "settle it: the surface owes Discord a refresh"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settle {
    QueueMessages,
    NowPlaying,
    Finished,
    Nothing,
}

impl Settle {
    /// `connected` is whether the bot was in a voice channel when the op ran.
    pub async fn after(
        self,
        cx: &OpCx,
        connected: bool,
        anchor: Option<(GenericChannelId, MessageId)>,
    ) {
        cx.data.surface.settle(self, cx, connected, anchor).await;
    }

    pub async fn now(self, cx: &OpCx, connected: bool) {
        self.after(cx, connected, None).await;
    }
}

/// An op's outcome, how to settle it, and whether the bot was connected. The fields
/// are private so a surface cannot settle with the wrong flag or forget to: it
/// reads the outcome with [`Done::outcome`], then settles with
/// [`Done::settle_now`] or [`Done::settle_after`], which hand the outcome back.
#[must_use = "settle it: call settle_now or settle_after"]
pub struct Done<T> {
    outcome: T,
    settle: Settle,
    connected: bool,
}

impl<T> Done<T> {
    /// Settle with no anchor.
    pub async fn settle_now(self, cx: &OpCx) -> T {
        self.settle.now(cx, self.connected).await;
        self.outcome
    }

    /// Settle below `anchor`, the surface's visible reply.
    pub async fn settle_after(self, cx: &OpCx, anchor: Option<(GenericChannelId, MessageId)>) -> T {
        self.settle.after(cx, self.connected, anchor).await;
        self.outcome
    }

    /// The outcome, for a surface that renders its reply before it settles.
    pub fn outcome(&self) -> &T {
        &self.outcome
    }

    /// How this op must be settled. Read-only, for tests and dispatchers that
    /// need to know; settling still goes through `settle_now`/`settle_after`.
    pub fn settle(&self) -> &Settle {
        &self.settle
    }

    /// The parts, for a surface that settles somewhere else (in the background,
    /// as `remote::move_by_id` does). The [`Settle`] is still owed.
    pub fn into_parts(self) -> (T, Settle, bool) {
        (self.outcome, self.settle, self.connected)
    }

    /// The same settle and flag, with the outcome mapped.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Done<U> {
        Done {
            outcome: f(self.outcome),
            settle: self.settle,
            connected: self.connected,
        }
    }
}

/// The lease, then the voice channel. In that order: a game refuses at once,
/// before voice is asked about (as `remote::move_by_id` always did).
pub(crate) async fn begin(cx: &OpCx) -> Result<QueueGuard, OpRefused> {
    let guard = cx
        .data
        .lock_queue(cx.guild_id, PlaybackOwner::Free, cx.actor.clone())
        .await
        .map_err(|e| match e {
            CrackedError::GameInProgress => OpRefused::GameInProgress,
            other => {
                tracing::warn!("lock_queue refused an op: {other}");
                OpRefused::GameInProgress
            },
        })?;
    if guard.voice().channel().await.is_none() {
        return Err(OpRefused::NotConnected);
    }
    Ok(guard)
}

#[cfg(test)]
mod test {
    use super::test_support::{cx_offline, GUILD as G};
    use super::*;
    use crate::music::{
        ops::test_support::{test_music_data, test_music_data_in},
        MusicData, PlaybackOwner,
    };
    use serenity::all::UserId;

    fn cx(data: MusicData) -> OpCx {
        OpCx {
            data,
            ..cx_offline()
        }
    }

    #[tokio::test]
    async fn settle_goes_through_the_surface() {
        use super::test_support::{music_data_recording, RecordingSurface};
        let surface = Arc::new(RecordingSurface::default());
        let cx = OpCx {
            data: music_data_recording(surface.clone()),
            ..cx_offline()
        };
        let anchor = (GenericChannelId::new(5), MessageId::new(6));
        Settle::NowPlaying.after(&cx, true, Some(anchor)).await;
        Settle::Finished.now(&cx, false).await;
        assert_eq!(
            *surface.settles.lock().unwrap(),
            vec![
                (Settle::NowPlaying, G, true, Some(anchor)),
                (Settle::Finished, G, false, None)
            ]
        );
    }

    #[tokio::test]
    async fn begin_refuses_when_not_connected_and_changes_nothing() {
        use super::test_support::{ids_of, queue_on};
        let data = test_music_data(); // Voices::offline(): no channel
        let ids = queue_on(&data, 2).await;
        let cx = OpCx {
            data: data.clone(),
            ..cx_offline()
        };
        assert!(matches!(begin(&cx).await, Err(OpRefused::NotConnected)));
        assert!(matches!(
            crate::music::ops::stop(&cx).await,
            Err(OpRefused::NotConnected)
        ));
        assert_eq!(ids_of(&data).await, ids);
    }

    #[tokio::test]
    async fn begin_hands_back_the_lease_when_connected() {
        let d = test_music_data_in(serenity::all::ChannelId::new(7));
        assert!(begin(&cx(d)).await.is_ok());
    }

    #[tokio::test]
    async fn begin_refuses_a_game_before_it_asks_about_voice() {
        let d = test_music_data();
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        assert!(matches!(
            begin(&cx(d)).await,
            Err(OpRefused::GameInProgress)
        ));
    }

    #[tokio::test]
    async fn no_call_is_not_connected() {
        let d = test_music_data();
        assert!(matches!(begin(&cx(d)).await, Err(OpRefused::NotConnected)));
    }

    #[tokio::test]
    async fn map_keeps_the_settle_and_the_flag() {
        let done = Done {
            outcome: 1,
            settle: Settle::QueueMessages,
            connected: true,
        }
        .map(|n| n + 1);
        assert_eq!(*done.outcome(), 2);
        let (outcome, settle, connected) = done.into_parts();
        assert_eq!(
            (outcome, settle, connected),
            (2, Settle::QueueMessages, true)
        );
    }

    #[test]
    fn refusals_map_to_the_errors_the_commands_replied_with() {
        use crack_common::messages::{
            FAIL_LOOP, FAIL_SEEK_OP, FAIL_SEEK_TIMED_OUT, FAIL_SKIP, OP_TRACK_ABSENT,
            OP_TRACK_PLAYING, OP_TRACK_STALE,
        };
        use songbird::error::JoinError;
        let cases: Vec<(OpRefused, String)> = vec![
            (
                OpRefused::NotConnected,
                CrackedError::NotConnected.to_string(),
            ),
            (
                OpRefused::NothingPlaying,
                CrackedError::NothingPlaying.to_string(),
            ),
            (OpRefused::QueueEmpty, CrackedError::QueueEmpty.to_string()),
            (
                OpRefused::GameInProgress,
                CrackedError::GameInProgress.to_string(),
            ),
            (
                OpRefused::Failed(Failure::Resume),
                CrackedError::FailedResume.to_string(),
            ),
            (
                OpRefused::Failed(Failure::Pause),
                CrackedError::Other("Failed to pause").to_string(),
            ),
            (
                OpRefused::Failed(Failure::Loop),
                CrackedError::Other(FAIL_LOOP).to_string(),
            ),
            (
                OpRefused::Failed(Failure::Skip),
                CrackedError::Other(FAIL_SKIP).to_string(),
            ),
            (
                OpRefused::Absent,
                CrackedError::Other(OP_TRACK_ABSENT).to_string(),
            ),
            (
                OpRefused::NowPlaying,
                CrackedError::Other(OP_TRACK_PLAYING).to_string(),
            ),
            (
                OpRefused::Stale,
                CrackedError::Other(OP_TRACK_STALE).to_string(),
            ),
            (
                OpRefused::SeekFailed("the track finished".to_owned()),
                CrackedError::Other(FAIL_SEEK_OP).to_string(),
            ),
            (
                OpRefused::SeekTimedOut,
                CrackedError::Other(FAIL_SEEK_TIMED_OUT).to_string(),
            ),
            (
                OpRefused::LeaveFailed(JoinError::TimedOut),
                CrackedError::from(JoinError::TimedOut).to_string(),
            ),
            (
                OpRefused::Invalid("Index for `at` out of bounds"),
                CrackedError::Other("Index for `at` out of bounds").to_string(),
            ),
            (
                OpRefused::OutOfRange {
                    what: "index",
                    got: 7,
                    min: 1,
                    max: 3,
                },
                CrackedError::NotInRange("index", 7, 1, 3).to_string(),
            ),
        ];
        for (refused, want) in cases {
            let label = format!("{refused:?}");
            assert_eq!(CrackedError::from(refused).to_string(), want, "{label}");
        }
    }

    #[test]
    fn web_actors_name_the_op() {
        let a = Actor::web(UserId::new(9), "skip");
        assert_eq!(a.command(), "dashboard skip");
        assert_eq!(a.source(), crate::music::audit::Source::Web);
    }
}
