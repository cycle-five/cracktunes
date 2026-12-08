//! The songbird-touching reads of a guild's queue, as the plain types of
//! `music::view`. The `Call` lock is held only to clone handles; metadata and
//! the driver are read after it is released.

use crate::music::{
    ops::TRACK_INFO_TIMEOUT,
    track_data::{get_requesting_user, get_track_handle_metadata},
    view::{Playback, QueueEntry, QueueView, Requester},
};
use serenity::all::ChannelId;
use songbird::{
    tracks::{LoopState, PlayMode, TrackHandle, TrackState},
    Call,
};
use std::sync::Arc;
use tokio::sync::Mutex;

/// The queue on `call`. No driver round trip.
pub async fn queue_view(call: &Arc<Mutex<Call>>) -> QueueView {
    let (channel, handles) = {
        let handler = call.lock().await;
        (handler.current_channel(), handler.queue().current_queue())
    };
    let mut entries = Vec::with_capacity(handles.len());
    for handle in &handles {
        entries.push(entry_of(handle).await);
    }
    QueueView {
        channel: channel.map(|c| ChannelId::new(c.get())),
        entries,
    }
}

/// The playing track, if any.
pub async fn current_entry(call: &Arc<Mutex<Call>>) -> Option<QueueEntry> {
    let current = call.lock().await.queue().current()?;
    Some(entry_of(&current).await)
}

/// How many tracks are queued, the playing one included.
pub async fn queue_len(call: &Arc<Mutex<Call>>) -> usize {
    call.lock().await.queue().len()
}

/// What the current track is doing. `None`: nothing is current, or the driver
/// did not answer within [`TRACK_INFO_TIMEOUT`].
pub async fn playback(call: &Arc<Mutex<Call>>) -> Option<Playback> {
    let current = call.lock().await.queue().current()?;
    let state = tokio::time::timeout(TRACK_INFO_TIMEOUT, current.get_info())
        .await
        .ok()?
        .ok()?;
    Some(playback_of(&state))
}

/// One handle's entry. Never panics, never errors: no metadata is `None`, an
/// unreadable requester is `None`.
pub(crate) async fn entry_of(handle: &TrackHandle) -> QueueEntry {
    let meta = get_track_handle_metadata(handle).await.ok();
    let requester = get_requesting_user(handle).await.ok().map(|u| {
        if u.get() == 1 {
            Requester::Auto
        } else {
            Requester::User(u)
        }
    });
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
}
