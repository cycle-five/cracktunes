//! Ops that end playback: stop everything, or leave voice.
use super::{begin, Done, OpCx, OpRefused, QueueGuard, Settle};
use crate::music::{disconnect::disconnect, queue::stop_queue, MusicData};
use crack_common::message::CrackedMessage;
use songbird::error::JoinError;

#[derive(Debug)]
pub struct Stopped {
    pub removed: usize,
}
#[derive(Debug)]
pub struct Left;

impl Stopped {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Stop
    }
}
impl Left {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Leaving
    }
}

/// Turns autoplay off, then stops everything. Settles `Finished`.
pub async fn stop(cx: &OpCx) -> Result<Done<Stopped>, OpRefused> {
    // As /stop always did: a refusal (a game, no call) changes nothing, so
    // the lease and the call come first. Then autoplay goes off before the
    // queue is emptied, so the End that `stop_queue` fires does not refill it.
    // `set_autoplay` is a settings write, not Discord HTTP: the lease may
    // be held across it.
    let g = begin(cx).await?;
    cx.data.set_autoplay(cx.guild_id, false).await;
    stop_on(&g, &cx.data).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub(crate) async fn stop_on(g: &QueueGuard, data: &MusicData) -> Result<Done<Stopped>, OpRefused> {
    let removed = g.queue().len();
    if removed > 0 {
        stop_queue(g).await;
    }
    // Then the lookups still out for this server end: the queue is already
    // empty, so nothing they were for can start playing meanwhile. 🪤 An empty
    // queue may still have one: autoplay's pick holds no place while it is
    // looked up, and it would start after the `/stop`.
    let cancelled = data.resolver.cancel_guild(g.guild_id());
    if removed == 0 && cancelled == 0 {
        return Err(OpRefused::NothingPlaying);
    }
    Ok(Done {
        outcome: Stopped { removed },
        settle: Settle::Finished,
        connected: true,
    })
}

/// Leaves voice. Takes no lease, as `/leave` never did: it must work during a
/// `/gp` game. `disconnect` records the discard itself. Settles `Finished`.
pub async fn leave(cx: &OpCx) -> Result<Done<Left>, OpRefused> {
    match disconnect(&cx.data, cx.guild_id, cx.actor.clone()).await {
        Ok(()) => {
            tracing::info!("Driver successfully removed.");
            Ok(Done {
                outcome: Left,
                settle: Settle::Finished,
                connected: false,
            })
        },
        Err(JoinError::NoCall) => Err(OpRefused::NotConnected),
        Err(err) => {
            tracing::error!("Driver could not be removed: {}", err);
            Err(OpRefused::LeaveFailed(err))
        },
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::{audit::Action, ops::test_support::*};
    use crack_common::errors::CrackedError;
    use std::sync::Arc;

    #[tokio::test]
    async fn stop_empties_the_queue_and_settles_finished() {
        let (data, _, mut rx) = queue_of(3).await;
        let g = guard(&data).await;
        let d = stop_on(&g, &data).await.unwrap();
        assert_eq!(
            (d.outcome().removed, d.settle().clone()),
            (3, Settle::Finished)
        );
        assert!(ids_of(&data).await.is_empty());
        assert!(matches!(
            recorded(&mut rx).as_slice(),
            [Action::Stop { removed: 3 }]
        ));
    }

    /// A lookup of `guild` that never returns, started on `data`'s resolver.
    fn hanging_lookup(
        data: &crate::music::MusicData,
        guild: serenity::all::GuildId,
    ) -> tokio::task::JoinHandle<(
        Result<crate::music::lookup::Found, crate::music::resolver::RunError>,
        usize,
    )> {
        use crate::music::{lookup::*, resolver::*, view::Requester};
        let resolver = data.resolver.clone();
        let queues = data.queues.clone();
        tokio::spawn(async move {
            let result = resolver
                .run(
                    Job {
                        guild,
                        owner: Requester::User(serenity::all::UserId::new(9)),
                        kind: Kind::List,
                        block: None,
                        place: None,
                        label: "q".to_owned(),
                    },
                    Lookup {
                        query: crack_types::QueryType::Keywords("q".to_owned()),
                        starts_now: false,
                    },
                )
                .await;
            // What the queue held when the lookup learned it was cancelled.
            (result, queues.len_of(guild))
        })
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_ends_the_servers_lookups_and_no_others() {
        use crate::music::resolver::{Resolver, RunError};
        let (data, _, _) = queue_of(1).await;
        let scripted = Arc::new(crate::music::lookup::ScriptedBackend::new().hanging("q"));
        let data = crate::music::MusicData {
            resolver: Resolver::new(4, scripted),
            ..data
        };
        let ours = hanging_lookup(&data, GUILD);
        let other = hanging_lookup(&data, serenity::all::GuildId::new(77));
        tokio::task::yield_now().await;
        let g = guard(&data).await;
        let _ = stop_on(&g, &data).await.unwrap();
        let (result, left) = ours.await.unwrap();
        assert!(matches!(result, Err(RunError::Cancelled)));
        assert_eq!(left, 0, "the queue was cleared before the cancel");
        tokio::task::yield_now().await;
        assert!(!other.is_finished(), "another server's lookup runs on");
        other.abort();
    }

    /// Autoplay looks its pick up over a queue that ran out, and the pick holds
    /// no place in it.
    #[tokio::test(start_paused = true)]
    async fn stopping_an_empty_queue_still_ends_a_lookup() {
        use crate::music::resolver::{Resolver, RunError};
        let (data, _, _) = queue_of(0).await;
        let scripted = Arc::new(crate::music::lookup::ScriptedBackend::new().hanging("q"));
        let data = crate::music::MusicData {
            resolver: Resolver::new(4, scripted),
            ..data
        };
        let pick = hanging_lookup(&data, GUILD);
        tokio::task::yield_now().await;
        let g = guard(&data).await;
        let stopped = stop_on(&g, &data).await.unwrap();
        assert_eq!(stopped.outcome().removed, 0);
        assert!(matches!(pick.await.unwrap().0, Err(RunError::Cancelled)));
        assert!(
            matches!(stop_on(&g, &data).await, Err(OpRefused::NothingPlaying)),
            "nothing is left to stop"
        );
    }

    #[tokio::test]
    async fn stopping_nothing_is_nothing_playing() {
        let (data, _, _) = queue_of(0).await;
        let g = guard(&data).await;
        assert!(matches!(
            stop_on(&g, &data).await,
            Err(OpRefused::NothingPlaying)
        ));
    }

    #[tokio::test]
    async fn leaving_with_no_call_is_not_connected() {
        let cx = cx_offline();
        assert!(matches!(leave(&cx).await, Err(OpRefused::NotConnected)));
    }

    #[tokio::test]
    async fn stop_with_no_call_is_not_connected_and_leaves_autoplay_alone() {
        let cx = cx_offline();
        cx.data.set_autoplay(cx.guild_id, true).await;
        assert!(matches!(stop(&cx).await, Err(OpRefused::NotConnected)));
        assert!(cx.data.get_autoplay(cx.guild_id).await);
    }

    #[tokio::test]
    async fn leaving_during_a_game_takes_no_lease() {
        let cx = cx_offline();
        cx.data
            .claim_playback(cx.guild_id, crate::music::PlaybackOwner::Game)
            .unwrap();
        // A lease would refuse GameInProgress; leave must reach the manager.
        assert!(matches!(leave(&cx).await, Err(OpRefused::NotConnected)));
    }

    #[test]
    fn outcomes_say_what_the_commands_always_said() {
        assert_eq!(Stopped { removed: 1 }.message(), CrackedMessage::Stop);
        assert_eq!(Left.message(), CrackedMessage::Leaving);
    }

    #[test]
    fn a_failed_leave_maps_to_the_join_error() {
        let want = CrackedError::from(JoinError::TimedOut).to_string();
        let got = CrackedError::from(OpRefused::LeaveFailed(JoinError::TimedOut)).to_string();
        assert_eq!(got, want);
    }
}
