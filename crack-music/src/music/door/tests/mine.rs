//! What `/myqueue` does with a shelf.

use super::{
    actor, entries, kept, parked, played, shelf, stored, titles, world, world_with, ANN, BOB, HERE,
    THERE,
};
use crate::music::{
    door::active_elsewhere,
    mine::{self, Cleared, Created, Removed, Saved, Switched},
    moves,
    player::PlaySource,
    policy::Sticky,
    queue::{self, new_track},
    shelf::{Shelf, QUEUE_LIMIT},
    view::Standing,
    PlaybackOwner,
};
use crate::saved_song::SavedSong;
use crack_common::errors::CrackedError;

/// `/play` of an uploaded file, which has no link that lasts.
async fn upload(data: &crate::music::MusicData) {
    let file = PlaySource::url("https://cdn.discordapp.com/attachments/1/2/u.mp3".to_owned());
    let track = new_track(file, None, Some(ANN));
    crate::music::door::adding(data, ANN, HERE, actor(), async |guard, turn| {
        queue::enqueue_track_back(guard, turn, track).await;
        Ok(())
    })
    .await
    .expect("added");
}

/// Ann's `a0` playing, then `a1` and `a2`.
async fn playing(data: &crate::music::MusicData) {
    for name in ["a0", "a1", "a2"] {
        played(data, ANN, HERE, name).await;
    }
}

#[tokio::test]
async fn a_new_queue_is_refused_while_one_plays() {
    let (data, _) = world();
    playing(&data).await;
    let made = mine::create(&data, ANN, None).await.unwrap();
    assert_eq!(made, Created::Playing);
    assert_eq!(
        shelf(&data, ANN).await,
        [kept(Some(HERE), &["a0", "a1", "a2"])]
    );
}

/// A shelf over its limit loses one queue to a new one, not all over it.
#[tokio::test]
async fn a_new_queue_drops_one_queue_at_most() {
    let (data, store) = world();
    for name in ["old", "middle", "newer"] {
        played(&data, BOB, HERE, "b").await;
        played(&data, ANN, HERE, name).await;
        parked(&data, ANN).await;
    }
    assert_eq!(shelf(&data, ANN).await.len(), QUEUE_LIMIT + 1);
    let Created::Made { dropped } = mine::create(&data, ANN, Some("mix".into())).await.unwrap()
    else {
        panic!("refused");
    };
    assert_eq!(dropped.map(|q| q.len()), Some(1));
    let after = [
        kept(None, &[]),
        kept(None, &["newer"]),
        kept(None, &["middle"]),
    ];
    assert_eq!(shelf(&data, ANN).await, after);
    assert_eq!(stored(&store, ANN).await.len(), 3);
    // The empty one in front is the new one the next time: nothing falls.
    let again = mine::create(&data, ANN, Some("other".into()))
        .await
        .unwrap();
    assert_eq!(again, Created::Made { dropped: None });
    let mine = mine::show(&data, ANN).await.unwrap();
    assert_eq!(mine.slot().unwrap().name.as_deref(), Some("other"));
    assert_eq!(shelf(&data, ANN).await, after);
}

#[tokio::test]
async fn saving_takes_the_songs_out_and_leaves_what_the_rules_say() {
    for sticky in [Sticky::Off, Sticky::Always] {
        let (data, store) = world_with(QUEUE_LIMIT, sticky);
        playing(&data).await;
        upload(&data).await;
        let saved = mine::save(&data, ANN, actor()).await.unwrap();
        let moved = moves::Moved {
            songs: 3,
            stayed: 1,
            copied: sticky == Sticky::Always,
        };
        assert_eq!(saved, Saved::Now { moved, from: HERE }, "{sticky:?}");
        assert_eq!(shelf(&data, ANN).await, [kept(None, &["a0", "a1", "a2"])]);
        assert_eq!(
            stored(&store, ANN).await,
            [(None, ["a0", "a1", "a2"].map(str::to_owned).to_vec())]
        );
        let images = entries(&data, HERE)
            .iter()
            .filter(|e| e.standing == Standing::Image { locked: false })
            .count();
        // The one playing is a copy too.
        assert_eq!(images, if sticky == Sticky::Off { 0 } else { 3 });
        let again = mine::save(&data, ANN, actor()).await.unwrap();
        assert_eq!(again, Saved::Already);
    }
    let (data, _) = world();
    assert_eq!(
        mine::save(&data, ANN, actor()).await.unwrap(),
        Saved::NoQueue
    );
}

#[tokio::test]
async fn switching_saves_the_queue_in_use_and_brings_the_other_forward() {
    let (data, _) = world();
    played(&data, BOB, HERE, "b").await;
    played(&data, ANN, HERE, "old").await;
    parked(&data, ANN).await;
    played(&data, ANN, HERE, "new0").await;
    played(&data, ANN, HERE, "new1").await;
    let behind = mine::show(&data, ANN).await.unwrap();
    let old = behind.queues().nth(1).unwrap().id;
    let front = behind.slot().unwrap().id;

    let current = mine::switch(&data, ANN, actor(), &front.to_string()).await;
    assert_eq!(current.unwrap(), Switched::Current);
    let unknown = mine::switch(&data, ANN, actor(), "no such").await;
    assert_eq!(unknown.unwrap(), Switched::Unknown);
    assert_eq!(titles(&data, HERE), ["b", "new0", "new1"]);

    let switched = mine::switch(&data, ANN, actor(), &old.to_string()).await;
    let Switched::To { to, saved } = switched.unwrap() else {
        panic!("not switched");
    };
    assert_eq!(to.id, old);
    let moved = moves::Moved {
        songs: 2,
        stayed: 0,
        copied: false,
    };
    assert_eq!(saved, Some((moved, HERE)));
    assert_eq!(
        shelf(&data, ANN).await,
        [kept(None, &["old"]), kept(None, &["new0", "new1"])]
    );
}

#[tokio::test]
async fn a_queue_is_switched_to_by_name() {
    let (data, _) = world();
    mine::create(&data, ANN, Some("Road".into())).await.unwrap();
    assert!(mine::rename(&data, ANN, "Road Trip".into()).await.unwrap());
    let found = mine::switch(&data, ANN, actor(), "road trip").await;
    assert_eq!(found.unwrap(), Switched::Current);
    assert!(!mine::rename(&data, BOB, "x".into()).await.unwrap());
}

#[tokio::test]
async fn one_song_is_removed_by_its_number_from_the_server_or_the_shelf() {
    let (data, _) = world();
    playing(&data).await;
    for wrong in [0, 3] {
        let none = mine::remove(&data, ANN, actor(), wrong).await.unwrap();
        assert_eq!(none, Removed::NoSuch, "{wrong}");
    }
    let removed = mine::remove(&data, ANN, actor(), 2).await.unwrap();
    let Removed::Song { song, from } = removed else {
        panic!("{removed:?}");
    };
    assert_eq!(song.metadata().title.as_deref(), Some("a2"));
    assert_eq!(from, Some(HERE));
    assert_eq!(titles(&data, HERE), ["a0", "a1"]);
    // The playing song is one of the queue's, without a number.
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["a0", "a1"])]);

    parked(&data, ANN).await;
    let removed = mine::remove(&data, ANN, actor(), 1).await.unwrap();
    assert!(
        matches!(removed, Removed::Song { from: None, .. }),
        "{removed:?}"
    );
    assert_eq!(shelf(&data, ANN).await, [kept(None, &["a1"])]);
    let none = mine::remove(&data, BOB, actor(), 1).await.unwrap();
    assert_eq!(none, Removed::NoQueue);
}

/// The waiting songs go, uploads too, and no image is left; the song playing
/// goes on, and another's songs stay.
#[tokio::test]
async fn clearing_destroys_the_queue_and_its_waiting_songs() {
    let (data, store) = world_with(QUEUE_LIMIT, Sticky::Always);
    playing(&data).await;
    played(&data, BOB, HERE, "b").await;
    upload(&data).await;
    let cleared = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    let gone = Cleared::Gone {
        songs: 3,
        from: Some(HERE),
        copy: false,
    };
    assert_eq!(cleared, gone);
    assert_eq!(titles(&data, HERE), ["a0", "b"]);
    assert_eq!(shelf(&data, ANN).await, []);
    assert!(stored(&store, ANN).await.is_empty());
    let none = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    assert_eq!(none, Cleared::NoQueue);
}

#[tokio::test]
async fn clearing_a_saved_queue_says_how_many_went() {
    let (data, _) = world();
    playing(&data).await;
    parked(&data, ANN).await;
    let cleared = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    assert_eq!(
        cleared,
        Cleared::Gone {
            songs: 3,
            from: None,
            copy: false
        }
    );
    assert_eq!(shelf(&data, ANN).await, []);
}

/// During a game in the server the queue is in, nothing is taken out of it.
/// Elsewhere the queues can still be changed.
#[tokio::test]
async fn a_game_where_the_queue_is_refuses_and_changes_nothing() {
    let (data, _) = world();
    mine::create(&data, ANN, Some("behind".into()))
        .await
        .unwrap();
    crate::music::door::adding(&data, ANN, HERE, actor(), async |_, _| Ok(()))
        .await
        .unwrap();
    playing(&data).await;
    data.claim_playback(HERE, PlaybackOwner::Game).unwrap();
    let before = shelf(&data, ANN).await;
    let game = |e: CrackedError| assert!(matches!(e, CrackedError::GameInProgress), "{e}");
    game(mine::save(&data, ANN, actor()).await.unwrap_err());
    game(mine::remove(&data, ANN, actor(), 1).await.unwrap_err());
    game(mine::clear(&data, ANN, actor(), HERE).await.unwrap_err());
    assert_eq!(shelf(&data, ANN).await, before);
    assert_eq!(titles(&data, HERE), ["a0", "a1", "a2"]);
}

#[tokio::test]
async fn the_server_a_queue_would_come_from_is_the_other_one_only() {
    let (data, _) = world();
    assert_eq!(active_elsewhere(&data, ANN, HERE), None);
    playing(&data).await;
    assert_eq!(active_elsewhere(&data, ANN, HERE), None);
    assert_eq!(active_elsewhere(&data, ANN, THERE), Some(HERE));
}

/// Ann's `a1` and `a2` saved out of [`HERE`], where a copy of them plays on.
async fn saved_with_a_copy(data: &crate::music::MusicData) {
    playing(data).await;
    mine::save(data, ANN, actor()).await.unwrap();
    assert_eq!(titles(data, HERE), ["a0", "a1", "a2"]);
}

#[tokio::test]
async fn clearing_ends_the_callers_loose_copy_where_it_is_run() {
    let (data, _) = world_with(QUEUE_LIMIT, Sticky::Always);
    saved_with_a_copy(&data).await;
    played(&data, BOB, HERE, "b0").await;
    played(&data, BOB, HERE, "b1").await;
    mine::save(&data, BOB, actor()).await.unwrap();
    let cleared = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    // The copy is of the queue's songs: they are said once.
    let gone = Cleared::Gone {
        songs: 3,
        from: None,
        copy: true,
    };
    assert_eq!(cleared, gone);
    assert_eq!(titles(&data, HERE), ["a0", "b0", "b1"], "Bob's copy stays");
    assert_eq!(shelf(&data, ANN).await, []);

    // No queue any more, and a copy here: clear takes it.
    let (data, _) = world_with(QUEUE_LIMIT, Sticky::Always);
    saved_with_a_copy(&data).await;
    mine::clear(&data, ANN, actor(), THERE).await.unwrap();
    assert_eq!(titles(&data, HERE), ["a0", "a1", "a2"], "run elsewhere");
    let cleared = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    let gone = Cleared::Gone {
        songs: 2,
        from: None,
        copy: true,
    };
    assert_eq!(cleared, gone);
    assert_eq!(titles(&data, HERE), ["a0"]);
    let none = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    assert_eq!(none, Cleared::NoQueue);
}

#[tokio::test]
async fn clearing_leaves_a_locked_copy() {
    let (data, _) = world();
    playing(&data).await;
    let mut slot = data.slots.open(ANN).await.unwrap();
    moves::save(&data, &mut slot, actor(), Some(true))
        .await
        .unwrap();
    drop(slot);
    let cleared = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    let gone = Cleared::Gone {
        songs: 3,
        from: None,
        copy: false,
    };
    assert_eq!(cleared, gone);
    assert_eq!(titles(&data, HERE), ["a0", "a1", "a2"]);
    let none = mine::clear(&data, ANN, actor(), HERE).await.unwrap();
    assert_eq!(none, Cleared::NoQueue);
}

/// Discord can submit a suggestion's label in place of its value.
#[tokio::test]
async fn a_queue_is_switched_to_by_the_label_it_was_offered_as() {
    let (data, _) = world_with(5, Sticky::Off);
    let long = "n".repeat(100);
    for name in [None, None, Some(long.as_str()), Some("front")] {
        let mut slot = data.slots.open(ANN).await.unwrap();
        let id = slot.create(name.map(str::to_owned)).unwrap().id;
        slot.add(id, vec![song("s")]).unwrap();
        assert!(slot.commit().await);
    }
    let ids = |shelf: &Shelf| shelf.queues().map(|q| q.id).collect::<Vec<_>>();
    let before = ids(&mine::show(&data, ANN).await.unwrap());
    let switch = async |which: &str| match mine::switch(&data, ANN, actor(), which).await.unwrap() {
        Switched::To { to, .. } => to.id,
        other => panic!("{which}: {other:?}"),
    };
    // Two have one label: the nearer one.
    assert_eq!(switch("Your queue · 1 song").await, before[2]);
    // A label too long for a choice is submitted cut.
    let cut = format!("{long} · 1 song")
        .chars()
        .take(100)
        .collect::<String>();
    assert_eq!(switch(&cut).await, before[1]);
}

fn song(title: &str) -> SavedSong {
    SavedSong {
        title: Some(title.to_owned()),
        ..SavedSong::default()
    }
}

/// Ann's `a0` playing `into` seconds of 200, and nothing else of anyone's.
async fn only_song_at(data: &crate::music::MusicData, into: u64) {
    super::playing::song_at_url(data, ANN, HERE, "a0", super::link("a0")).await;
    let queue = data.queues.get(HERE);
    let id = queue.current().expect("a0").id;
    queue
        .seek(id, std::time::Duration::from_secs(into), None)
        .await;
}

/// The queue's song is listed though no move would take it: in its last
/// seconds, or an upload.
#[tokio::test]
async fn the_playing_song_is_shown_whatever_its_place() {
    for kind in ["nearly done", "upload"] {
        let (data, _) = world();
        match kind {
            "upload" => upload(&data).await,
            _ => only_song_at(&data, 195).await,
        }
        let mine = mine::show(&data, ANN).await.unwrap();
        let now = mine::now_playing(&data, &mine);
        assert!(now.is_some_and(|now| !now.listed), "{kind}");
    }
}

#[tokio::test]
async fn saving_a_queue_with_only_a_finishing_song_says_so() {
    let (data, _) = world();
    only_song_at(&data, 60).await;
    {
        let mut slot = data.slots.open(ANN).await.unwrap();
        let finishes = crate::music::policy::Playing::Finishes;
        moves::park_from_server(&data, &mut slot, actor(), None, finishes)
            .await
            .unwrap();
    }
    let saved = mine::save(&data, ANN, actor()).await.unwrap();
    assert_eq!(saved, Saved::Finishing { there: HERE });
}
