//! Skips: what plays changes, so they settle `NowPlaying`.
use super::{begin, Done, Failure, OpCx, OpRefused, QueueGuard, Settle};
use crate::{
    music::connected::get_voice_channel_for_user,
    music::{
        queue::{drain_after_current, force_skip_top_track},
        remote::TrackSummary,
    },
};
use crack_common::format::TrackLabel;
use crack_common::message::CrackedMessage;
use serenity::all::{GuildId, UserId};

/// What a skip did: what plays now, and how many tracks went.
#[derive(Debug)]
pub struct Skipped {
    /// The track that was playing when the skip ran.
    pub skipped: Option<TrackSummary>,
    pub now: Option<TrackSummary>,
    pub count: usize,
    /// After the skip the queue's current entry is still loading.
    pub loading: bool,
}

/// A vote: counted, or it carried and the track was skipped.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "a short-lived return value; TrackSummary gained the artist"
)]
pub enum Vote {
    Voted { missing: usize },
    Skipped(Skipped),
}

impl Skipped {
    /// What `/skip` always said: the next track, or "skipped" / "skipped all".
    pub fn message(&self) -> CrackedMessage {
        match &self.now {
            Some(t) => CrackedMessage::SkipTo(TrackLabel {
                title: t.title.clone(),
                url: t.url.clone(),
                duration: t.duration,
            }),
            None if self.loading => CrackedMessage::Skip,
            None if self.count > 1 => CrackedMessage::SkipAll,
            None => CrackedMessage::Skip,
        }
    }
}

/// Skip `count` tracks (the playing one included). With `expect`, only if the
/// playing track is still that id.
pub async fn skip(
    cx: &OpCx,
    count: usize,
    expect: Option<uuid::Uuid>,
) -> Result<Done<Skipped>, OpRefused> {
    let g = begin(cx).await?;
    skip_on(&g, count, expect).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub(crate) async fn skip_on(
    g: &QueueGuard,
    count: usize,
    expect: Option<uuid::Uuid>,
) -> Result<Done<Skipped>, OpRefused> {
    let queue = g.queue();
    let (was, now, count, loading) = {
        let was = queue
            .current()
            .filter(|e| !e.pending)
            .ok_or(OpRefused::NothingPlaying)?;
        if expect.is_some_and(|id| id != was.id) {
            return Err(OpRefused::Stale);
        }
        let count = count.max(1).min(queue.len());
        drain_after_current(g, count - 1).await;
        // `force_skip_top_track` has no `Err` path today.
        force_skip_top_track(g)
            .await
            .map_err(|_| OpRefused::Failed(Failure::Skip))?;
        // A loading entry behind it is not "now playing".
        let current = queue.current();
        let loading = current.as_ref().is_some_and(|e| e.pending);
        (was, current.filter(|e| !e.pending), count, loading)
    };
    let skipped = Some(TrackSummary::from(&was));
    let now = now.as_ref().map(TrackSummary::from);
    Ok(Done {
        outcome: Skipped {
            skipped,
            now,
            count,
            loading,
        },
        settle: Settle::NowPlaying,
        connected: true,
    })
}

/// Votes needed: half the listeners in the bot's channel, as /voteskip always did.
pub(crate) fn skip_threshold(in_channel: usize) -> usize {
    in_channel / 2
}

/// Count `voter`; `Err(missing)` while the votes fall short of `threshold`.
pub(crate) async fn cast_vote(
    data: &crate::music::MusicData,
    guild_id: GuildId,
    voter: UserId,
    threshold: usize,
) -> Result<(), usize> {
    let mut map = data.guild_cache_map.lock().await;
    let votes = &mut map.entry(guild_id).or_default().current_skip_votes;
    votes.insert(voter);
    if votes.len() >= threshold {
        Ok(())
    } else {
        Err(threshold - votes.len())
    }
}

/// Vote to skip. Clearing the votes after a skip is the track-end handler's
/// job (`forget_skip_votes`).
pub async fn voteskip(cx: &OpCx, voter: UserId) -> Result<Done<Vote>, OpRefused> {
    let in_channel = {
        let guild = cx.cache.guild(cx.guild_id).ok_or(OpRefused::NotConnected)?;
        let bot_channel = get_voice_channel_for_user(&guild, &cx.cache.current_user().id)
            .map_err(|_| OpRefused::NotConnected)?;
        guild
            .voice_states
            .iter()
            .filter(|v| v.channel_id == Some(bot_channel))
            .count()
    };
    let g = begin(cx).await?;
    if g.queue().current().is_none_or(|e| e.pending) {
        return Err(OpRefused::NothingPlaying);
    }
    match cast_vote(&cx.data, cx.guild_id, voter, skip_threshold(in_channel)).await {
        Ok(()) => Ok(skip_on(&g, 1, None).await?.map(Vote::Skipped)),
        Err(missing) => Ok(Done {
            outcome: Vote::Voted { missing },
            settle: Settle::Nothing,
            connected: true,
        }),
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::{audit::Action, ops::test_support::*};

    #[tokio::test]
    async fn skip_one_plays_the_next_and_settles_now_playing() {
        let (data, ids, mut rx) = queue_of(3).await;
        let g = guard(&data).await;
        let done = skip_on(&g, 1, None).await.unwrap();
        assert_eq!(*done.settle(), Settle::NowPlaying);
        assert_eq!(done.outcome().now.as_ref().map(|t| t.id), Some(ids[1]));
        assert_eq!(ids_of(&data).await, ids[1..].to_vec());
        assert!(matches!(
            recorded(&mut rx).as_slice(),
            [Action::Skip { track: Some(_) }]
        ));
    }

    #[tokio::test]
    async fn skipping_a_pending_front_is_nothing_playing_and_changes_nothing() {
        use crate::music::{guild_queue::Place, view::Requester};
        let (data, _, mut rx) = queue_of(0).await;
        let g = guard(&data).await;
        let r = g
            .queue()
            .reserve(Requester::Auto, "later".into(), Place::Back);
        let behind = g
            .queue()
            .reserve(Requester::Auto, "behind".into(), Place::Back);
        recorded(&mut rx);
        assert!(matches!(
            skip_on(&g, 2, None).await,
            Err(OpRefused::NothingPlaying)
        ));
        assert_eq!(ids_of(&data).await, vec![r.id(), behind.id()]);
        assert!(recorded(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn skipping_to_a_loading_entry_names_nothing_as_now_playing() {
        use crate::music::{guild_queue::Place, view::Requester};
        let (data, _, _) = queue_of(1).await;
        let g = guard(&data).await;
        let _loading = g
            .queue()
            .reserve(Requester::Auto, "later".into(), Place::Back);
        let done = skip_on(&g, 1, None).await.unwrap();
        assert!(done.outcome().now.is_none());
    }

    #[tokio::test]
    async fn skip_n_drains_then_skips() {
        let (data, ids, _) = queue_of(5).await;
        let g = guard(&data).await;
        let _ = skip_on(&g, 3, None).await.unwrap();
        assert_eq!(ids_of(&data).await, ids[3..].to_vec());
    }

    #[tokio::test]
    async fn skipping_more_than_queued_empties_it() {
        let (data, _, _) = queue_of(2).await;
        let g = guard(&data).await;
        let done = skip_on(&g, 9, None).await.unwrap();
        assert!(ids_of(&data).await.is_empty());
        assert_eq!(done.outcome().count, 2);
        assert!(done.outcome().now.is_none());
    }

    #[tokio::test]
    async fn skipping_zero_skips_one() {
        let (data, ids, _) = queue_of(3).await;
        let g = guard(&data).await;
        let done = skip_on(&g, 0, None).await.unwrap();
        assert_eq!(done.outcome().count, 1);
        assert_eq!(done.outcome().now.as_ref().map(|t| t.id), Some(ids[1]));
        assert_eq!(ids_of(&data).await, ids[1..].to_vec());
    }

    #[tokio::test]
    async fn a_stale_expect_skips_nothing() {
        let (data, ids, mut rx) = queue_of(3).await;
        let g = guard(&data).await;
        let got = skip_on(&g, 1, Some(ids[1])).await;
        assert!(matches!(got, Err(OpRefused::Stale)));
        assert_eq!(ids_of(&data).await, ids);
        assert!(recorded(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn the_current_expect_skips() {
        let (data, ids, _) = queue_of(2).await;
        let g = guard(&data).await;
        let _ = skip_on(&g, 1, Some(ids[0])).await.unwrap();
        assert_eq!(ids_of(&data).await, vec![ids[1]]);
    }

    #[tokio::test]
    async fn skipping_an_empty_queue_is_nothing_playing() {
        let (data, _, _) = queue_of(0).await;
        let g = guard(&data).await;
        assert!(matches!(
            skip_on(&g, 1, None).await,
            Err(OpRefused::NothingPlaying)
        ));
    }

    #[test]
    fn the_threshold_is_half_the_channel() {
        assert_eq!(skip_threshold(4), 2);
        assert_eq!(skip_threshold(3), 1);
        assert_eq!(skip_threshold(1), 0);
    }

    #[test]
    fn the_message_names_what_plays_next_or_says_skipped() {
        use crate::music::remote::TrackSummary;
        let next = TrackSummary {
            id: uuid::Uuid::nil(),
            title: Some("x".into()),
            artist: None,
            url: Some("https://e/x".into()),
            duration: None,
            requester: None,
            pending: false,
        };
        assert!(matches!(
            Skipped {
                skipped: None,
                now: Some(next),
                count: 1,
                loading: false
            }
            .message(),
            CrackedMessage::SkipTo(_)
        ));
        assert!(matches!(
            Skipped {
                skipped: None,
                now: None,
                count: 1,
                loading: false
            }
            .message(),
            CrackedMessage::Skip
        ));
        assert!(matches!(
            Skipped {
                skipped: None,
                now: None,
                count: 2,
                loading: false
            }
            .message(),
            CrackedMessage::SkipAll
        ));
    }

    #[test]
    fn skip_reply_with_a_loading_entry_left_is_not_skip_all() {
        let said = |loading| {
            Skipped {
                skipped: None,
                now: None,
                count: 3,
                loading,
            }
            .message()
        };
        assert!(matches!(said(true), CrackedMessage::Skip));
        assert!(matches!(said(false), CrackedMessage::SkipAll));
    }

    #[tokio::test]
    async fn skip_names_the_track_it_skipped() {
        let (data, ids, _) = queue_of(3).await;
        let g = guard(&data).await;
        let done = skip_on(&g, 1, Some(ids[0])).await.unwrap();
        let s = done.outcome();
        assert_eq!(s.skipped.as_ref().map(|t| t.id), Some(ids[0]));
        assert_eq!(
            s.skipped.as_ref().and_then(|t| t.title.as_deref()),
            Some("t0")
        );
    }

    #[tokio::test]
    async fn votes_count_distinct_voters_against_the_threshold() {
        let data = crate::music::ops::test_support::test_music_data();
        let (a, b) = (UserId::new(5), UserId::new(6));
        assert_eq!(cast_vote(&data, GUILD, a, 2).await, Err(1));
        assert_eq!(cast_vote(&data, GUILD, a, 2).await, Err(1));
        assert_eq!(cast_vote(&data, GUILD, b, 2).await, Ok(()));
        assert_eq!(cast_vote(&data, GuildId::new(2), a, 0).await, Ok(()));
    }
}
