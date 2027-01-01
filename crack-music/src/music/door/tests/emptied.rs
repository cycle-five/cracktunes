//! A room that empties: everyone's queue is saved first, and only the queue of
//! whoever emptied it is destroyed.

use super::{
    actor, entries, kept, link, play_loading, played, scripted, shelf, stored, titled, titles,
    until, within, world, world_with, ANN, BOB, HERE, ROOM, SOON, THERE,
};
use crate::music::{
    audit::{Actor, BotReason},
    disconnect::disconnect,
    door::adding,
    lookup::ScriptedBackend,
    ops::{self, test_support::*, Filled, OpCx, OpRefused},
    player::PlaySource,
    policy::Sticky,
    queue::{self, new_track},
    shelf::{Slots, QUEUE_LIMIT},
    view::Standing,
    MusicData, PlaybackOwner,
};
use crack_common::messages::{CLEARED, LEAVING, STOPPED};
use serenity::all::UserId;
use std::time::Duration;

const CAT: UserId = UserId::new(300);

fn cx(data: &MusicData, who: UserId) -> OpCx {
    OpCx {
        data: data.clone(),
        actor: Actor::web(who, "test"),
        ..cx_offline()
    }
}

/// Ann's `a0` playing, then `a1`, Bob's `b1` and Cat's `c1`.
async fn three(data: &MusicData) {
    for (who, name) in [(ANN, "a0"), (ANN, "a1"), (BOB, "b1"), (CAT, "c1")] {
        played(data, who, HERE, name).await;
    }
}

fn bot(why: BotReason) -> Actor {
    Actor::bot(why)
}

/// Bob's and Cat's queues are parked, in memory and in the store.
async fn others_are_parked(data: &MusicData, store: &crate::music::shelf::MemoryShelfStore) {
    for (who, song) in [(BOB, "b1"), (CAT, "c1")] {
        assert_eq!(shelf(data, who).await, [kept(None, &[song])], "{who}");
        assert_eq!(
            stored(store, who).await,
            [(None, vec![song.to_owned()])],
            "{who}"
        );
    }
}

#[tokio::test]
async fn clear_saves_the_others_and_destroys_the_clearers_queue() {
    let (data, store) = world();
    three(&data).await;
    let done = ops::clear(&cx(&data, ANN)).await.unwrap();
    assert_eq!(
        done.outcome().message().to_string(),
        format!("{CLEARED} Saved 2 people's queues for later.")
    );
    assert_eq!(titles(&data, HERE), ["a0"]);
    assert_eq!(shelf(&data, ANN).await, []);
    assert!(stored(&store, ANN).await.is_empty());
    others_are_parked(&data, &store).await;
}

#[tokio::test]
async fn one_other_persons_queue_is_said_in_the_singular() {
    let (data, _) = world();
    played(&data, ANN, HERE, "a0").await;
    played(&data, BOB, HERE, "b1").await;
    let done = ops::stop(&cx(&data, ANN)).await.unwrap();
    assert_eq!(
        done.outcome().message().to_string(),
        format!("{STOPPED} Saved 1 person's queue for later.")
    );
}

#[tokio::test]
async fn clearing_only_ones_own_songs_says_what_it_always_did() {
    let (data, _) = world();
    played(&data, ANN, HERE, "a0").await;
    played(&data, ANN, HERE, "a1").await;
    let done = ops::clear(&cx(&data, ANN)).await.unwrap();
    assert_eq!(done.outcome().message().to_string(), CLEARED);
    assert_eq!(done.outcome().removed, 1);
    assert_eq!(shelf(&data, ANN).await, []);
}

#[tokio::test]
async fn stop_saves_the_others_and_leaves_nothing_behind_of_the_stoppers() {
    for sticky in [Sticky::Off, Sticky::Always] {
        let (data, store) = world_with(QUEUE_LIMIT, sticky);
        three(&data).await;
        let done = ops::stop(&cx(&data, ANN)).await.unwrap();
        assert_eq!(
            done.outcome().message().to_string(),
            format!("{STOPPED} Saved 2 people's queues for later."),
            "{sticky:?}"
        );
        assert!(titles(&data, HERE).is_empty(), "{sticky:?}");
        assert_eq!(shelf(&data, ANN).await, [], "{sticky:?}");
        others_are_parked(&data, &store).await;
    }
}

#[tokio::test]
async fn leave_saves_the_others_and_destroys_the_leavers_queue() {
    let (data, store) = world();
    three(&data).await;
    let done = ops::leave(&cx(&data, ANN)).await.unwrap();
    assert_eq!(
        done.outcome().message().to_string(),
        format!("{LEAVING} Saved 2 people's queues for later.")
    );
    assert!(titles(&data, HERE).is_empty());
    assert_eq!(shelf(&data, ANN).await, []);
    others_are_parked(&data, &store).await;
}

/// Somebody whose shelf is held when the bot is told to leave is counted with
/// those already saved.
#[tokio::test]
async fn leave_counts_a_queue_whose_shelf_is_held() {
    let (data, _) = world();
    three(&data).await;
    let held = data.slots.open(BOB).await.unwrap();
    let done = within("leave", ops::leave(&cx(&data, ANN))).await.unwrap();
    assert_eq!(
        done.outcome().message().to_string(),
        format!("{LEAVING} Saved 2 people's queues for later.")
    );
    drop(held);
    within("bob is saved", async {
        while shelf(&data, BOB).await != [kept(None, &["b1"])] {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_bot_that_is_kicked_or_idles_out_saves_everyones_queue() {
    for why in [BotReason::Kicked, BotReason::IdleTimeout] {
        let (data, store) = world();
        three(&data).await;
        disconnect(&data, HERE, bot(why)).await.unwrap();
        assert!(titles(&data, HERE).is_empty());
        assert_eq!(shelf(&data, ANN).await, [kept(None, &["a0", "a1"])]);
        others_are_parked(&data, &store).await;
    }
}

/// Another command has the server's lease: the kick waits for nobody.
#[tokio::test]
async fn a_kick_while_the_lease_is_held_still_saves_everyone() {
    let (data, store) = world();
    three(&data).await;
    let held = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    within("the kick", disconnect(&data, HERE, bot(BotReason::Kicked)))
        .await
        .unwrap();
    assert_eq!(shelf(&data, ANN).await, [kept(None, &["a0", "a1"])]);
    others_are_parked(&data, &store).await;
    drop(held);
}

#[tokio::test]
async fn a_kick_while_a_shelf_is_held_saves_it_once_it_is_let_go() {
    let (data, store) = world();
    three(&data).await;
    let held = data.slots.open(BOB).await.unwrap();
    tokio::time::timeout(SOON, disconnect(&data, HERE, bot(BotReason::Kicked)))
        .await
        .expect("waits for no shelf")
        .unwrap();
    assert_eq!(shelf(&data, CAT).await, [kept(None, &["c1"])]);
    drop(held);
    until("Bob's queue", || {
        data.slots
            .peek(BOB)
            .is_some_and(|s| s.queues().all(|q| q.len() == 1) && data.slots.active().is_empty())
    })
    .await;
    others_are_parked(&data, &store).await;
}

/// Nobody keeps a dropped list for ever.
#[tokio::test(start_paused = true)]
async fn a_dropped_list_is_let_go_after_a_minute_of_waiting_for_a_shelf() {
    let (data, _) = world();
    three(&data).await;
    let held = data.slots.open(BOB).await.unwrap();
    disconnect(&data, HERE, bot(BotReason::Kicked))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert_eq!(data.queues.leaving(HERE).len(), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(data.queues.leaving(HERE).is_empty());
    drop(held);
}

#[tokio::test]
async fn a_dropped_list_is_let_go_once_everyone_is_saved() {
    let (data, _) = world();
    three(&data).await;
    disconnect(&data, HERE, bot(BotReason::Kicked))
        .await
        .unwrap();
    assert!(data.queues.leaving(HERE).is_empty());
}

/// Whoever holds a shelf finds their songs in the dropped list.
#[tokio::test]
async fn a_list_that_was_dropped_is_still_read_by_who_looks() {
    let (data, _) = world();
    three(&data).await;
    data.queues
        .discard(HERE, &bot(BotReason::Kicked), Some(ROOM));
    let mut slot = data.slots.open(BOB).await.unwrap();
    assert!(crate::music::door::settle(&data, &mut slot));
    drop(slot);
    assert_eq!(shelf(&data, BOB).await, [kept(None, &["b1"])]);
}

/// Review focus: the song and the queue end up in one place.
#[tokio::test]
async fn a_kick_while_a_play_resolves_parks_the_song_as_it_was_asked_for() {
    let (data, _) = world();
    let data = scripted(data, ScriptedBackend::new().hanging("slow"));
    played(&data, ANN, HERE, "a0").await;
    let place = play_loading(&data, ANN, HERE, "slow").await;
    let moved = place.moved();
    disconnect(&data, HERE, bot(BotReason::Kicked))
        .await
        .unwrap();
    assert!(moved.is_set(), "the play was not told its place moved");
    let track = new_track(PlaySource::url(link("slow")), Some(titled("slow")), None);
    let filled = ops::fill(&data, actor(), place, track).await.unwrap();
    assert!(matches!(filled, Filled::Moved), "{filled:?}");
    let slot = data.slots.open(ANN).await.unwrap();
    assert_eq!(slot.queues().map(|q| q.len()).collect::<Vec<_>>(), [2]);
    assert!(entries(&data, HERE).is_empty());
}

/// The shelf is held, so the queue is saved later; the play is told at once
/// that its song moved, before its lookup is ended.
#[tokio::test]
async fn a_kick_while_a_shelf_is_held_tells_a_play_its_song_moved() {
    for (actor, saved) in [
        (bot(BotReason::Kicked), true),
        // Who makes the bot leave loses their queue: that song was removed.
        (Actor::web(ANN, "test"), false),
    ] {
        let (data, _) = world();
        let data = scripted(data, ScriptedBackend::new().hanging("slow"));
        played(&data, ANN, HERE, "a0").await;
        let place = play_loading(&data, ANN, HERE, "slow").await;
        let moved = place.moved();
        let held = data.slots.open(ANN).await.unwrap();
        disconnect(&data, HERE, actor).await.unwrap();
        assert_eq!(moved.is_set(), saved);
        drop(held);
    }
}

/// A command that took the lease before the list was dropped adds to it: the
/// song is on the shelf.
#[tokio::test]
async fn a_song_added_to_a_list_already_dropped_is_saved() {
    for first in [false, true] {
        let (data, _) = world();
        if !first {
            played(&data, ANN, HERE, "a0").await;
            played(&data, ANN, HERE, "a1").await;
        }
        let track = new_track(PlaySource::url(link("x")), Some(titled("x")), Some(ANN));
        adding(&data, ANN, HERE, actor(), async |guard, turn| {
            disconnect(&data, HERE, bot(BotReason::Kicked)).await.ok();
            queue::enqueue_track_back(guard, turn, track).await;
            Ok(())
        })
        .await
        .unwrap();
        until("the shelf", || data.slots.active().is_empty()).await;
        let slot = data.slots.open(ANN).await.unwrap();
        let songs: usize = slot.queues().map(|q| q.len()).sum();
        assert_eq!(songs, if first { 1 } else { 3 }, "first: {first}");
    }
}

/// A move waiting for the lease of a server the bot is leaving loses nothing.
#[tokio::test]
async fn a_park_waiting_for_the_lease_saves_what_a_kick_dropped() {
    let (data, _) = world();
    three(&data).await;
    let held = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let mut slot = data.slots.open(BOB).await.unwrap();
    let kicked = async {
        tokio::time::sleep(SOON).await;
        disconnect(&data, HERE, bot(BotReason::Kicked))
            .await
            .unwrap();
        drop(held);
    };
    let save = crate::music::moves::save(&data, &mut slot, actor(), None);
    let (saved, ()) = tokio::join!(save, kicked);
    saved.unwrap();
    drop(slot);
    assert_eq!(shelf(&data, BOB).await, [kept(None, &["b1"])]);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test puts a play between the two halves of a clear"
)]
async fn a_song_added_right_after_a_clear_stays() {
    let (data, _) = world();
    three(&data).await;
    let saved = crate::music::door::empty(
        &data,
        HERE,
        crate::music::policy::Emptied::ByMember(ANN),
        crate::music::policy::Playing::Finishes,
        actor(),
    )
    .await;
    assert_eq!(saved.people, 2);
    played(&data, BOB, HERE, "new").await;
    let guard = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    queue::clear_from_saved(&guard, 1, &saved).await;
    drop(guard);
    assert_eq!(titles(&data, HERE), ["a0", "new"]);
}

/// A game starts: everyone's queue is parked, the host's too, and it takes the
/// lease as the game.
#[tokio::test]
async fn a_game_that_starts_saves_everyones_queue() {
    let (data, store) = world();
    three(&data).await;
    data.claim_playback(HERE, PlaybackOwner::Game).unwrap();
    let saved = crate::music::door::empty(
        &data,
        HERE,
        crate::music::policy::Emptied::ByItself,
        crate::music::policy::Playing::Saved,
        actor(),
    )
    .await;
    assert_eq!(saved.people, 3);
    assert!(titles(&data, HERE).is_empty());
    assert_eq!(shelf(&data, ANN).await, [kept(None, &["a0", "a1"])]);
    others_are_parked(&data, &store).await;
}

/// Images are left by no emptied room.
#[tokio::test]
async fn parking_in_an_emptied_room_leaves_no_image() {
    let (data, _) = world_with(QUEUE_LIMIT, Sticky::Always);
    three(&data).await;
    let _ = ops::clear(&cx(&data, ANN)).await.unwrap();
    assert!(entries(&data, HERE)
        .iter()
        .all(|e| e.standing == Standing::Own));
    assert_eq!(titles(&data, HERE), ["a0"]);
}

#[tokio::test]
async fn a_clear_with_nothing_to_clear_saves_and_destroys_nothing() {
    let (data, _) = world();
    played(&data, ANN, HERE, "a0").await;
    assert!(matches!(
        ops::clear(&cx(&data, ANN)).await,
        Err(OpRefused::QueueEmpty)
    ));
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["a0"])]);
}

/// Nothing playing, the clearer's song still loading at the front.
#[tokio::test]
async fn a_clear_removes_the_clearers_loading_front() {
    let (data, _) = world();
    let data = scripted(data, ScriptedBackend::new().hanging("slow"));
    let _place = play_loading(&data, ANN, HERE, "slow").await;
    played(&data, BOB, THERE, "elsewhere").await;
    let guard = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    // A second place, so that there is something to clear.
    let _second = ops::reserve(
        &guard,
        &turn(crate::music::view::Requester::User(ANN)),
        "slower".into(),
        crate::music::guild_queue::Place::Back,
    )
    .await;
    drop(guard);
    let _ = ops::clear(&cx(&data, ANN)).await.unwrap();
    assert!(entries(&data, HERE).is_empty());
}

#[tokio::test]
async fn without_a_database_clear_stop_and_leave_do_what_they_did() {
    let data = MusicData {
        slots: Slots::default(),
        ..crate::music::ops::test_support::test_music_data_in(ROOM)
    };
    three(&data).await;
    let done = ops::clear(&cx(&data, ANN)).await.unwrap();
    assert_eq!(done.outcome().message().to_string(), CLEARED);
    assert_eq!(done.outcome().removed, 3);
    three(&data).await;
    let done = ops::stop(&cx(&data, ANN)).await.unwrap();
    assert_eq!(done.outcome().message().to_string(), STOPPED);
    assert!(titles(&data, HERE).is_empty());
    three(&data).await;
    let done = ops::leave(&cx(&data, ANN)).await.unwrap();
    assert_eq!(done.outcome().message().to_string(), LEAVING);
    assert!(titles(&data, HERE).is_empty());
    assert!(data.queues.leaving(HERE).is_empty());
}
