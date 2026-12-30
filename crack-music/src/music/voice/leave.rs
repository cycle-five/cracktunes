//! Leaving voice discards the queue, and it does so without the queue lease
//! and without waiting for anyone's shelf:
//! `/leave` must work even during a `/gp` game. This is the one way out, so
//! the discard is recorded like any other queue change. See `music::audit`.

use crate::music::{
    audit::{emit, Action, Actor, AuditEvent},
    door, MusicData,
};
use serenity::all::GuildId;
use songbird::error::JoinError;

/// Leave, then drop the list, saving everyone's songs from it, and record what
/// was discarded (only if the leave succeeded). `actor`'s own queue is
/// destroyed when a person asked for this. Returns how many others' songs were
/// saved, or the leave's error, so each caller keeps its own handling.
pub async fn disconnect(
    data: &MusicData,
    guild_id: GuildId,
    actor: Actor,
) -> Result<usize, JoinError> {
    // The leave reads what is registered (connected or not) before it removes
    // it: what is registered is what is discarded.
    let discarded = data.queues.len_of(guild_id);
    let result = data.voices.of(guild_id).leave().await;
    // Only a leave that happened is recorded: a failed one (gateway down) leaves
    // the Call and its queue in place.
    let mut saved = 0;
    if let Ok(voice) = &result {
        // Before the lookups end: theirs are places still to be saved.
        saved = door::leave(data, guild_id, &actor, *voice);
        // The queue is gone: lookups still out for its places end with it.
        data.resolver.cancel_guild(guild_id);
        if discarded > 0 {
            emit(
                data.audit_tx.as_ref(),
                AuditEvent {
                    at: chrono::Utc::now(),
                    guild_id,
                    voice_channel: *voice,
                    actor,
                    action: Action::Leave { discarded },
                },
            );
        }
    }
    result.map(|_| saved)
}

#[cfg(test)]
mod test {
    use crate::music::audit::{Action, Actor, AuditEvent, BotReason};
    use crate::music::voice::{disconnect, VoiceState, Voices};
    use crate::music::{ops::test_support::test_music_data_on, MusicData};
    use serenity::all::GuildId;

    const G: GuildId = GuildId::new(5);

    fn data_with_audit() -> (MusicData, tokio::sync::mpsc::Receiver<AuditEvent>) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let voices = Voices::new(songbird::Config::default());
        (
            MusicData {
                audit_tx: Some(tx),
                ..test_music_data_on(voices)
            },
            rx,
        )
    }

    /// Register a `Call` on `data`'s voices without connecting, with `n` offline tracks.
    async fn register(data: &MusicData, n: usize) {
        data.voices.register(G);
        let guard = data
            .lock_queue(
                G,
                crate::music::PlaybackOwner::Free,
                Actor::bot(BotReason::Autopause),
            )
            .await
            .unwrap();
        for i in 0..n {
            crate::music::queue::enqueue_track_back(
                &guard,
                &crate::music::ops::test_support::turn(crate::music::view::Requester::Auto),
                crate::music::queue::new_track(
                    crate::music::player::PlaySource::url(format!("https://example.invalid/{i}")),
                    None,
                    None,
                ),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_leave_records_the_channel_it_left_and_forgets_the_call() {
        let (data, mut rx) = data_with_audit();
        register(&data, 2).await;
        while rx.try_recv().is_ok() {}
        disconnect(&data, G, Actor::bot(BotReason::IdleTimeout))
            .await
            .expect("an unconnected Call leaves Ok");
        let e = rx.try_recv().expect("recorded");
        assert_eq!(e.action, Action::Leave { discarded: 2 });
        assert_eq!(e.actor, Actor::bot(BotReason::IdleTimeout));
        // An unconnected registered call has no channel to name.
        assert_eq!(e.voice_channel, None);
        assert!(rx.try_recv().is_err(), "exactly one record");
        assert_eq!(data.voices.of(G).state().await, VoiceState::Absent);
        assert_eq!(data.queues.len_of(G), 0);
    }

    #[tokio::test]
    async fn disconnect_records_how_many_tracks_it_discarded() {
        let (data, mut rx) = data_with_audit();
        register(&data, 2).await;
        while rx.try_recv().is_ok() {}
        disconnect(&data, G, Actor::bot(BotReason::IdleTimeout))
            .await
            .expect("an unconnected Call leaves Ok");
        let e = rx.try_recv().expect("recorded");
        assert_eq!(e.action, Action::Leave { discarded: 2 });
        assert_eq!(e.actor, Actor::bot(BotReason::IdleTimeout));
    }

    #[tokio::test]
    async fn leaving_discards_the_queue() {
        let (data, _rx) = data_with_audit();
        register(&data, 3).await;
        assert_eq!(data.queues.len_of(G), 3);
        disconnect(&data, G, Actor::bot(BotReason::IdleTimeout))
            .await
            .expect("an unconnected Call leaves Ok");
        assert_eq!(data.queues.len_of(G), 0);
    }

    /// A lookup of `G` that never returns, started on `data`'s resolver.
    fn hanging_lookup(
        data: &MusicData,
    ) -> tokio::task::JoinHandle<
        Result<crate::music::lookup::Found, crate::music::resolver::RunError>,
    > {
        use crate::music::{lookup::*, resolver::*, view::Requester};
        let resolver = data.resolver.clone();
        tokio::spawn(async move {
            resolver
                .run(
                    Job {
                        guild: G,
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
                .await
        })
    }

    #[tokio::test(start_paused = true)]
    async fn leaving_ends_the_servers_lookups() {
        use crate::music::resolver::{Resolver, RunError};
        let (data, _rx) = data_with_audit();
        let scripted =
            std::sync::Arc::new(crate::music::lookup::ScriptedBackend::new().hanging("q"));
        let data = MusicData {
            resolver: Resolver::new(4, scripted),
            ..data
        };
        register(&data, 1).await;
        let lookup = hanging_lookup(&data);
        tokio::task::yield_now().await;
        disconnect(&data, G, Actor::bot(BotReason::IdleTimeout))
            .await
            .expect("an unconnected Call leaves Ok");
        assert!(matches!(lookup.await.unwrap(), Err(RunError::Cancelled)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_leave_leaves_the_lookups_running() {
        use crate::music::resolver::Resolver;
        let (data, _rx) = data_with_audit();
        let scripted =
            std::sync::Arc::new(crate::music::lookup::ScriptedBackend::new().hanging("q"));
        let data = MusicData {
            resolver: Resolver::new(4, scripted),
            ..data
        };
        let lookup = hanging_lookup(&data);
        tokio::task::yield_now().await;
        // No Call is registered, so the leave fails.
        assert!(disconnect(&data, G, Actor::bot(BotReason::IdleTimeout))
            .await
            .is_err());
        tokio::task::yield_now().await;
        assert!(!lookup.is_finished());
        lookup.abort();
    }

    #[tokio::test]
    async fn a_failed_leave_keeps_the_queue() {
        let (data, _rx) = data_with_audit();
        // No Call is registered, so the leave fails; the guild's queue stays.
        let guard = data
            .lock_queue(
                G,
                crate::music::PlaybackOwner::Free,
                Actor::bot(BotReason::Autopause),
            )
            .await
            .unwrap();
        let new = vec![crate::music::queue::new_track(
            crate::music::player::PlaySource::url("https://example.invalid/x"),
            None,
            None,
        )
        .into_new_entry()];
        guard
            .queue()
            .push_back(crate::music::guild_queue::NewBlock::of(&new), new);
        drop(guard);
        assert!(disconnect(&data, G, Actor::bot(BotReason::Kicked))
            .await
            .is_err());
        assert_eq!(data.queues.len_of(G), 1);
    }

    #[tokio::test]
    async fn disconnecting_with_nothing_queued_records_nothing() {
        let (data, mut rx) = data_with_audit();
        // A registered but empty Call, so the `discarded > 0` check is what is tested.
        data.voices.register(G);
        let _ = disconnect(&data, G, Actor::bot(BotReason::Kicked)).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn disconnect_does_not_wait_for_the_lease() {
        let (data, _rx) = data_with_audit();
        let _held = data
            .lock_queue(
                G,
                crate::music::PlaybackOwner::Free,
                Actor::bot(BotReason::Game),
            )
            .await
            .unwrap();
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            disconnect(&data, G, Actor::bot(BotReason::Kicked)),
        )
        .await
        .expect("disconnect must not take the queue lease");
    }
}
