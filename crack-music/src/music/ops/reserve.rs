//! Hold a place in the queue for a track still being resolved, then fill it
//! with the track (or give it up). `/play` reserves under the lease, replies
//! at once, resolves with no lease held, and fills.
//!
//! 🔑 The lease is never held across the resolve: [`reserve`] takes the
//! caller's guard, [`fill`] takes its own.
use crate::music::{
    audit::{track_ref_of, Action, Actor, AddAt},
    guild_queue::{Held, Place, Reservation},
    queue::QueuedTrack,
    turn::Turn,
    view::QueueEntry,
    MusicData, PlaybackOwner, QueueGuard,
};
use crack_common::errors::CrackedError;
use serenity::all::GuildId;
use std::sync::Arc;

/// Where an add put its tracks, as the audit log says it.
pub(crate) fn add_at(at: Place) -> AddAt {
    match at {
        Place::Back => AddAt::Back,
        Place::Next => AddAt::Front,
    }
}

/// What a fill did.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "one value per /play, read once; boxing the entry would only add a deref for the caller"
)]
pub enum Filled {
    /// The track is queued where the place was; the entry as queued.
    Queued(QueueEntry),
    /// The place was removed meanwhile (`/remove`, `/skip`, `/stop`, the bot
    /// leaving); nothing was queued.
    Gone,
    /// The place left with its owner's queue, to be looked up where that went;
    /// nothing was queued here.
    Moved,
    /// A game owns playback: the place was given up and nothing was queued.
    GameInProgress,
}

/// Hold a place for a request made on `turn`, shown as `held` until the track
/// is known. Records a `Reserve`.
pub async fn reserve(guard: &QueueGuard, turn: &Turn, held: Held, at: Place) -> Reservation {
    let label = held.label.clone();
    let reservation = guard.queue().reserve_on(turn, held, at);
    guard
        .record(Action::Reserve {
            label,
            at: add_at(at),
        })
        .await;
    reservation
}

/// Hold a place for each of `held` in one new block labelled `label`,
/// owned by `turn`'s owner, at the back or next (`at`). Records one `Reserve` per place, as
/// [`reserve`] does for one.
pub async fn reserve_many(
    guard: &QueueGuard,
    turn: &Turn,
    label: String,
    held: Vec<Held>,
    at: Place,
) -> Vec<Reservation> {
    let labels: Vec<String> = held.iter().map(|h| h.label.clone()).collect();
    let reservations = guard.queue().reserve_many_on(turn, label, held, at);
    for label in labels {
        guard
            .record(Action::Reserve {
                label,
                at: add_at(at),
            })
            .await;
    }
    reservations
}

/// Put `track` in the place `r` holds, keeping the id `r` has (not the
/// track's own). Takes the lease itself, as `actor`, so the caller holds none
/// while it resolves. Records an `Add`.
///
/// # Errors
/// The lease was refused for a reason other than a game; the place is given
/// up.
pub async fn fill(
    data: &MusicData,
    actor: Actor,
    r: Reservation,
    track: QueuedTrack,
) -> Result<Filled, CrackedError> {
    let guild: GuildId = r.queue().guild();
    let guard = match data.lock_queue(guild, PlaybackOwner::Free, actor).await {
        Ok(guard) => guard,
        // `r` is dropped here, which gives the place up.
        Err(CrackedError::GameInProgress) => return Ok(Filled::GameInProgress),
        Err(e) => return Err(e),
    };
    let gone = if r.moved().is_set() {
        Filled::Moved
    } else {
        Filled::Gone
    };
    // A queue that was discarded and made anew is not the one `r` is in.
    if !Arc::ptr_eq(guard.queue(), r.queue()) {
        return Ok(gone);
    }
    let new = track.into_new_entry();
    let Some(entry) = guard.queue().fill(r.id(), new) else {
        return Ok(gone);
    };
    guard
        .record(Action::Add {
            tracks: vec![track_ref_of(&entry)],
            at: add_at(r.at()),
        })
        .await;
    Ok(Filled::Queued(entry))
}

/// Give up the place: the resolve failed. Nothing is announced or recorded.
pub async fn fail(r: Reservation) {
    r.queue().fail(r.id());
}

#[cfg(test)]
mod test {
    use super::super::test_support::{
        guard, ids_of, recorded, test_music_data, titled, turn, GUILD,
    };
    use super::*;
    use crate::music::{
        audit::{AuditEvent, BotReason},
        player::PlaySource,
        queue::new_track,
        view::{Requester, Standing},
    };
    use serenity::all::UserId;
    use tokio::sync::mpsc;

    fn data() -> (MusicData, mpsc::Receiver<AuditEvent>) {
        let (tx, rx) = mpsc::channel(256);
        (
            MusicData {
                audit_tx: Some(tx),
                ..test_music_data()
            },
            rx,
        )
    }

    fn actor() -> Actor {
        Actor::web(UserId::new(9), "test")
    }

    fn track(title: &str) -> QueuedTrack {
        new_track(
            PlaySource::url(format!("https://example.invalid/{title}")),
            Some(titled(title)),
            Some(UserId::new(9)),
        )
    }

    #[tokio::test]
    async fn fill_records_an_add() {
        let (data, mut rx) = data();
        let g = guard(&data).await;
        let r = reserve(
            &g,
            &turn(Requester::User(UserId::new(9))),
            "my label".into(),
            Place::Back,
        )
        .await;
        drop(g);
        assert!(matches!(
            &recorded(&mut rx)[..],
            [Action::Reserve { label, at: AddAt::Back }] if label == "my label"
        ));
        let id = r.id();
        let Filled::Queued(entry) = fill(&data, actor(), r, track("real")).await.unwrap() else {
            panic!("expected the track to be queued");
        };
        assert_eq!(
            (entry.id, entry.title(), entry.pending),
            (id, Some("real"), false)
        );
        assert_eq!(ids_of(&data).await, vec![id]);
        assert!(matches!(
            &recorded(&mut rx)[..],
            [Action::Add { at: AddAt::Back, tracks }]
                if tracks.len() == 1 && tracks[0].title.as_deref() == Some("real")
        ));
    }

    #[tokio::test]
    async fn the_entry_a_fill_hands_back_is_the_queued_one() {
        let (data, _rx) = data();
        let g = guard(&data).await;
        let r = reserve(&g, &turn(Requester::Auto), "x".into(), Place::Back).await;
        g.queue().set_standing(r.id(), Standing::Bought);
        drop(g);
        let Filled::Queued(entry) = fill(&data, actor(), r, track("real")).await.unwrap() else {
            panic!("not filled");
        };
        assert_eq!(entry.standing, Standing::Bought);
    }

    #[tokio::test]
    async fn fill_after_removal_queues_nothing() {
        let (data, mut rx) = data();
        let g = guard(&data).await;
        let r = reserve(&g, &turn(Requester::Auto), "x".into(), Place::Next).await;
        g.queue().stop_all();
        drop(g);
        recorded(&mut rx);
        assert!(matches!(
            fill(&data, actor(), r, track("real")).await.unwrap(),
            Filled::Gone
        ));
        assert!(ids_of(&data).await.is_empty());
        assert!(recorded(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn fail_gives_the_place_up_silently() {
        let (data, mut rx) = data();
        let g = guard(&data).await;
        let r = reserve(&g, &turn(Requester::Auto), "x".into(), Place::Back).await;
        recorded(&mut rx);
        fail(r).await;
        assert!(ids_of(&data).await.is_empty());
        assert!(recorded(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn fill_while_a_game_owns_playback_is_refused_and_cleans_up() {
        let (data, mut rx) = data();
        let g = guard(&data).await;
        let r = reserve(&g, &turn(Requester::Auto), "x".into(), Place::Back).await;
        drop(g);
        recorded(&mut rx);
        data.claim_playback(GUILD, PlaybackOwner::Game).unwrap();
        assert!(matches!(
            fill(&data, Actor::bot(BotReason::Autopause), r, track("real"))
                .await
                .unwrap(),
            Filled::GameInProgress
        ));
        assert!(ids_of(&data).await.is_empty());
        assert!(recorded(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn reserve_many_holds_each_place_and_records_one_reserve_each() {
        let (data, mut rx) = data();
        let g = guard(&data).await;
        let rs = reserve_many(
            &g,
            &turn(Requester::Auto),
            "2 tracks".into(),
            vec!["a".into(), "b".into()],
            Place::Back,
        )
        .await;
        drop(g);
        assert_eq!(
            ids_of(&data).await,
            rs.iter().map(|r| r.id()).collect::<Vec<_>>()
        );
        assert!(matches!(
            &recorded(&mut rx)[..],
            [
                Action::Reserve { label: a, at: AddAt::Back },
                Action::Reserve { label: b, at: AddAt::Back },
            ] if a == "a" && b == "b"
        ));
    }

    #[tokio::test]
    async fn reserve_many_next_records_each_place_as_front() {
        let (data, mut rx) = data();
        let g = guard(&data).await;
        let rs = reserve_many(
            &g,
            &turn(Requester::Auto),
            "2 tracks".into(),
            vec!["a".into(), "b".into()],
            Place::Next,
        )
        .await;
        drop(g);
        assert!(rs.iter().all(|r| r.at() == Place::Next));
        assert!(matches!(
            &recorded(&mut rx)[..],
            [
                Action::Reserve {
                    at: AddAt::Front,
                    ..
                },
                Action::Reserve {
                    at: AddAt::Front,
                    ..
                },
            ]
        ));
    }
}
