//! Ops that end playback: stop everything, or leave voice.
use super::{begin, Done, OpCx, OpRefused, QueueGuard, Settle};
use crate::music::{
    disconnect::disconnect,
    door::{self, Saved},
    policy::Playing,
    queue::stop_queue_saved,
    MusicData,
};
use crack_common::message::CrackedMessage;
use songbird::error::JoinError;

#[derive(Debug)]
pub struct Stopped {
    pub removed: usize,
    /// How many other people's queues were saved.
    pub saved: usize,
}
#[derive(Debug)]
pub struct Left {
    /// How many other people's queues were saved.
    pub saved: usize,
}

impl Stopped {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Stop.saving(self.saved)
    }
}
impl Left {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Leaving.saving(self.saved)
    }
}

/// Turns autoplay off, then stops everything. Settles `Finished`.
pub async fn stop(cx: &OpCx) -> Result<Done<Stopped>, OpRefused> {
    // As /stop always did: a refusal (a game, no call) changes nothing, so
    // the lease and the call come first. Then autoplay goes off before the
    // queue is emptied, so the End that `stop_queue` fires does not refill it.
    // `set_autoplay` is a settings write, not Discord HTTP: the lease may
    // be held across it.
    let mut g = begin(cx).await?;
    cx.data.set_autoplay(cx.guild_id, false).await;
    let mut saved = Saved::default();
    if cx.data.slots.available() {
        // A shelf is held before a lease: let go while they are saved.
        drop(g);
        let how = door::emptied_by(&cx.actor);
        let actor = cx.actor.clone();
        saved = door::empty(&cx.data, cx.guild_id, how, Playing::Saved, actor).await;
        g = begin(cx).await?;
    }
    stop_on(&g, &cx.data, &saved).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub(crate) async fn stop_on(
    g: &QueueGuard,
    data: &MusicData,
    saved: &Saved,
) -> Result<Done<Stopped>, OpRefused> {
    let removed = stop_queue_saved(g, saved).await;
    // Then the lookups still out for this server end, but for those of songs
    // that stay: the rest are gone, so nothing they were for can start playing
    // meanwhile. 🪤 An empty
    // queue may still have one: autoplay's pick holds no place while it is
    // looked up, and it would start after the `/stop`.
    let staying = g.queue().pending().into_iter().map(|(_, id)| id).collect();
    let cancelled = data.resolver.cancel_guild_except(g.guild_id(), &staying);
    if removed == 0 && cancelled == 0 && !saved.had_songs() {
        return Err(OpRefused::NothingPlaying);
    }
    Ok(Done {
        outcome: Stopped {
            removed,
            saved: saved.people,
        },
        settle: Settle::Finished,
        connected: true,
    })
}

/// Leaves voice. Takes no lease, as `/leave` never did: it must work during a
/// `/gp` game. `disconnect` records the discard itself. Settles `Finished`.
pub async fn leave(cx: &OpCx) -> Result<Done<Left>, OpRefused> {
    match disconnect(&cx.data, cx.guild_id, cx.actor.clone()).await {
        Ok(saved) => {
            tracing::info!("Driver successfully removed.");
            Ok(Done {
                outcome: Left { saved },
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
    use crate::music::{
        audit::{Action, Actor},
        ops::test_support::*,
    };
    use crack_common::errors::CrackedError;
    use std::sync::Arc;

    #[tokio::test]
    async fn stop_empties_the_queue_and_settles_finished() {
        let (data, _, mut rx) = queue_of(3).await;
        let g = guard(&data).await;
        let d = stop_on(&g, &data, &Saved::default()).await.unwrap();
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
        let _ = stop_on(&g, &data, &Saved::default()).await.unwrap();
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
        let stopped = stop_on(&g, &data, &Saved::default()).await.unwrap();
        assert_eq!(stopped.outcome().removed, 0);
        assert!(matches!(pick.await.unwrap().0, Err(RunError::Cancelled)));
        assert!(
            matches!(
                stop_on(&g, &data, &Saved::default()).await,
                Err(OpRefused::NothingPlaying)
            ),
            "nothing is left to stop"
        );
    }

    #[tokio::test]
    async fn stopping_nothing_is_nothing_playing() {
        let (data, _, _) = queue_of(0).await;
        let g = guard(&data).await;
        assert!(matches!(
            stop_on(&g, &data, &Saved::default()).await,
            Err(OpRefused::NothingPlaying)
        ));
    }

    /// A song that arrived once everyone's were saved stays, and so does the
    /// lookup for it.
    #[tokio::test(start_paused = true)]
    async fn stopping_leaves_a_song_asked_for_after_the_others_were_saved() {
        use crate::music::{
            door,
            guild_queue::Place,
            lookup::{Lookup, ScriptedBackend},
            policy::Emptied,
            resolver::{Job, Kind, Resolver},
            view::Requester,
        };
        let data = crate::music::MusicData {
            resolver: Resolver::new(4, Arc::new(ScriptedBackend::new().hanging("q"))),
            ..test_music_data_in(serenity::all::ChannelId::new(5))
        };
        let member = serenity::all::UserId::new(9);
        queue_on(&data, 2).await;
        let how = Emptied::ByMember(member);
        let saved = door::empty(
            &data,
            GUILD,
            how,
            crate::music::policy::Playing::Saved,
            Actor::web(member, "test"),
        )
        .await;
        let g = guard(&data).await;
        let late = turn(Requester::User(serenity::all::UserId::new(8)));
        let place = crate::music::ops::reserve(&g, &late, "q".into(), Place::Back).await;
        let resolver = data.resolver.clone();
        let job = Job {
            guild: GUILD,
            owner: late.owner(),
            kind: Kind::Single,
            block: Some(place.block()),
            place: Some(place.id()),
            label: "q".to_owned(),
        };
        let lookup = tokio::spawn(async move {
            let query = crack_types::QueryType::Keywords("q".to_owned());
            resolver
                .run(
                    job,
                    Lookup {
                        query,
                        starts_now: false,
                    },
                )
                .await
        });
        tokio::task::yield_now().await;
        let stopped = stop_on(&g, &data, &saved).await.unwrap();
        assert_eq!(stopped.outcome().removed, 2);
        assert_eq!(ids_of(&data).await, [place.id()]);
        tokio::task::yield_now().await;
        assert!(!lookup.is_finished(), "its lookup was cancelled");
        lookup.abort();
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
        let stopped = Stopped {
            removed: 1,
            saved: 0,
        };
        assert_eq!(stopped.message(), CrackedMessage::Stop);
        assert_eq!(Left { saved: 0 }.message(), CrackedMessage::Leaving);
    }

    #[test]
    fn a_failed_leave_maps_to_the_join_error() {
        let want = CrackedError::from(JoinError::TimedOut).to_string();
        let got = CrackedError::from(OpRefused::LeaveFailed(JoinError::TimedOut)).to_string();
        assert_eq!(got, want);
    }
}
