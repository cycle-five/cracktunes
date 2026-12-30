//! A restart and a crash, over people's queues: two processes sharing one
//! shelf store, and after each case every song in exactly one place.

use super::{announce_resumed, queue_shutdown, restore, shelf_shutdown, snapshot_call};
use crate::db::queue_snapshot::{QueueNote, QueueSnapshot, SnapshotTrack};
use crate::messaging::test_support::FakeTransport;
use crate::music::audit::{Actor, BotReason};
use crate::music::{queue, PlaybackOwner};
use crate::{Data, DataInner};
use async_trait::async_trait;
use crack_common::errors::CrackedError;
use crack_music::music::door;
use crack_music::music::keeper::{Keeper, Listeners};
use crack_music::music::shelf::{
    MemoryShelfStore, Shelf, ShelfStore, Slots, StoredQueue, Whereabouts, QUEUE_LIMIT,
};
use crack_music::music::view::{SeekOutcome, Standing};
use crack_music::music::voice::Voices;
use crack_testing::ResolvedTrack;
use crack_types::SavedTrack;
use serenity::all::{ChannelId, GuildId, UserId};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const VC: ChannelId = ChannelId::new(10);
const HERE: GuildId = GuildId::new(1);
const THERE: GuildId = GuildId::new(2);
const ANN: UserId = UserId::new(100);
const BOB: UserId = UserId::new(200);
const CAT: UserId = UserId::new(300);

/// A memory store whose reads can fail and whose writes can hang.
#[derive(Default)]
struct Store {
    inner: MemoryShelfStore,
    unreadable: AtomicBool,
    hanging: AtomicBool,
}

#[async_trait]
impl ShelfStore for Store {
    async fn load(&self, owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
        if self.unreadable.load(Ordering::SeqCst) {
            return Err(CrackedError::NoDatabasePool);
        }
        self.inner.load(owner).await
    }

    async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError> {
        if self.hanging.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.inner.save(shelf).await
    }
}

/// A process over `store`: nothing in memory yet.
fn process(store: &Arc<Store>) -> Data {
    Data(Arc::new(DataInner {
        slots: Slots::new(store.clone(), QUEUE_LIMIT),
        voices: Voices::offline_in(VC),
        ..Default::default()
    }))
}

async fn settle_tasks() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

fn track(name: &str, who: UserId) -> ResolvedTrack<'static> {
    let saved = SavedTrack::from_secs(
        format!("https://www.youtube.com/watch?v={name}"),
        Some(name.to_owned()),
        None,
        Some(200),
    );
    ResolvedTrack::from_saved(&saved).with_user_id(who)
}

/// `who` plays `names` in `guild`, as one request.
async fn play(data: &Data, who: UserId, guild: GuildId, names: &[&str]) {
    let tracks: Vec<_> = names.iter().map(|n| track(n, who)).collect();
    let actor = Actor::web(who, "test");
    door::adding(
        &data.music_data(),
        who,
        guild,
        actor,
        async |guard, turn| {
            queue::enqueue_resolved_tracks_back(guard, turn, tracks, reqwest::Client::new())
                .await?;
            Ok(())
        },
    )
    .await
    .expect("added");
    settle_tasks().await;
}

/// The restart's first half: what `guild` is written down as.
async fn shut_down(data: &Data, guild: GuildId) -> QueueSnapshot {
    shelf_shutdown(data, Duration::from_secs(1)).await;
    snapshot_call(data, guild, VC).await.expect("a queue")
}

async fn resume(data: &Data, guild: GuildId, snapshot: &QueueSnapshot) {
    restore(data, guild, snapshot, |_, _| async { SeekOutcome::Done })
        .await
        .expect("restored");
    settle_tasks().await;
}

fn titles(data: &Data, guild: GuildId) -> Vec<String> {
    data.queue(guild)
        .entries()
        .iter()
        .map(|e| e.title().unwrap().to_owned())
        .collect()
}

async fn shelf(data: &Data, who: UserId) -> Shelf {
    (*data.slots.open(who).await.expect("read")).clone()
}

/// The server and id of `who`'s active queue.
async fn active(data: &Data, who: UserId) -> Option<(GuildId, uuid::Uuid)> {
    let shelf = shelf(data, who).await;
    let slot = shelf.slot()?;
    match slot.at {
        Whereabouts::Active { guild, .. } => Some((guild, slot.id)),
        Whereabouts::Parked { .. } => None,
    }
}

/// The songs parked on `who`'s shelf.
async fn parked(data: &Data, who: UserId) -> Vec<String> {
    let shelf = shelf(data, who).await;
    let mut songs = Vec::new();
    for queue in shelf.queues() {
        if let Whereabouts::Parked { songs: kept, .. } = &queue.at {
            songs.extend(kept.iter().filter_map(|s| s.metadata().title));
        }
    }
    songs
}

/// How many places each song is in: both servers' lists and everyone's parked
/// queues.
async fn places(data: &Data) -> BTreeMap<String, usize> {
    let mut all = Vec::new();
    for guild in [HERE, THERE] {
        all.extend(titles(data, guild));
    }
    for who in [ANN, BOB, CAT] {
        all.extend(parked(data, who).await);
    }
    let mut places = BTreeMap::new();
    for song in all {
        *places.entry(song).or_insert(0) += 1;
    }
    places
}

/// Each of `songs` in one place, and nothing else anywhere.
async fn once(data: &Data, songs: &[&str]) {
    let expected: BTreeMap<String, usize> = songs.iter().map(|s| ((*s).to_owned(), 1)).collect();
    assert_eq!(places(data).await, expected);
}

/// BOB's `b0` playing in [`HERE`]; `b1`, ANN's `a0` and `a1`, CAT's `c0` and
/// BOB's `b2` waiting, in that order.
async fn three_playing(store: &Arc<Store>) -> Data {
    let data = process(store);
    play(&data, BOB, HERE, &["b0", "b1"]).await;
    play(&data, ANN, HERE, &["a0", "a1"]).await;
    play(&data, CAT, HERE, &["c0"]).await;
    play(&data, BOB, HERE, &["b2"]).await;
    data
}

const ALL: [&str; 6] = ["b0", "b1", "a0", "a1", "c0", "b2"];

#[tokio::test]
async fn three_owners_come_back_once_in_order_and_in_their_queues() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let order = titles(&old, HERE);
    let blocks = old.queue(HERE).blocks().len();
    let ids = [
        active(&old, ANN).await,
        active(&old, BOB).await,
        active(&old, CAT).await,
    ];
    let snapshot = shut_down(&old, HERE).await;
    assert!(snapshot.tracks.iter().all(|t| t.queue.is_some()));
    let new = process(&store);
    resume(&new, HERE, &snapshot).await;
    assert_eq!(titles(&new, HERE), order);
    assert_eq!(new.queue(HERE).blocks().len(), blocks);
    for (who, was) in [ANN, BOB, CAT].into_iter().zip(ids) {
        assert_eq!(active(&new, who).await, was);
        assert_eq!(shelf(&new, who).await.came_back(), was.map(|(_, id)| id));
        assert_eq!(shelf(&new, who).await.queues().count(), 1);
    }
    once(&new, &ALL).await;
}

#[tokio::test]
async fn a_room_not_resumed_leaves_everyone_parked() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    shut_down(&old, HERE).await;
    let new = process(&store);
    assert_eq!(parked(&new, ANN).await, ["a0", "a1"]);
    assert_eq!(parked(&new, BOB).await, ["b0", "b1", "b2"]);
    assert_eq!(parked(&new, CAT).await, ["c0"]);
}

/// BOB does something between the start and the resume.
async fn bob_first(meanwhile: impl AsyncFnOnce(&Data)) -> Data {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let snapshot = shut_down(&old, HERE).await;
    let new = process(&store);
    meanwhile(&new).await;
    settle_tasks().await;
    resume(&new, HERE, &snapshot).await;
    new
}

async fn bring(data: &Data, guild: GuildId) {
    door::bring(&data.music_data(), BOB, guild, Actor::web(BOB, "test"))
        .await
        .expect("brought");
}

#[tokio::test]
async fn a_queue_loaded_elsewhere_is_not_brought_back() {
    let new = bob_first(async |new| bring(new, THERE).await).await;
    // The song that was playing went with its owner's queue.
    assert_eq!(titles(&new, HERE), ["a0", "a1", "c0"]);
    assert_eq!(titles(&new, THERE), ["b0", "b1", "b2"]);
    once(&new, &ALL).await;
}

#[tokio::test]
async fn a_new_queue_elsewhere_leaves_the_old_one_parked() {
    let new = bob_first(async |new| play(new, BOB, THERE, &["x"]).await).await;
    assert_eq!(titles(&new, HERE), ["a0", "a1", "c0"]);
    assert_eq!(parked(&new, BOB).await, ["b0", "b1", "b2"]);
    once(&new, &["b0", "b1", "a0", "a1", "c0", "b2", "x"]).await;
}

#[tokio::test]
async fn a_new_queue_here_leaves_the_old_one_parked() {
    let new = bob_first(async |new| play(new, BOB, HERE, &["x"]).await).await;
    assert_eq!(titles(&new, HERE), ["x", "a0", "a1", "c0"]);
    assert_eq!(parked(&new, BOB).await, ["b0", "b1", "b2"]);
    once(&new, &["b0", "b1", "a0", "a1", "c0", "b2", "x"]).await;
}

#[tokio::test]
async fn a_queue_loaded_here_already_is_not_doubled() {
    let new = bob_first(async |new| bring(new, HERE).await).await;
    assert_eq!(titles(&new, HERE), ["b0", "b1", "b2", "a0", "a1", "c0"]);
    assert!(active(&new, BOB).await.is_some());
    once(&new, &ALL).await;
}

/// The rows as v0.65.0 wrote them.
const OLD_ROWS: &str = r#"[
    {"url":"https://www.youtube.com/watch?v=b0","title":"b0","artist":null,
     "duration_secs":200,"requester":200,"thumbnail":null,
     "block":"00000000-0000-0000-0000-000000000001","block_label":"b","block_owner":200},
    {"url":"https://www.youtube.com/watch?v=b1","title":"b1","artist":null,
     "duration_secs":200,"requester":200,"thumbnail":null,
     "block":"00000000-0000-0000-0000-000000000001","block_label":"b","block_owner":200},
    {"url":"https://www.youtube.com/watch?v=a0","title":"a0","artist":null,
     "duration_secs":200,"requester":100,"thumbnail":null,
     "block":"00000000-0000-0000-0000-000000000002","block_label":"a","block_owner":100}
]"#;

fn old_snapshot() -> QueueSnapshot {
    let tracks: Vec<SnapshotTrack> = serde_json::from_str(OLD_ROWS).expect("v0.65.0's rows");
    QueueSnapshot {
        guild_id: HERE.get() as i64,
        voice_channel_id: VC.get() as i64,
        text_channel_id: None,
        status_channel_id: None,
        status_message_id: None,
        position_ms: 0,
        paused: false,
        looping: false,
        autoplay: false,
        tracks,
    }
}

fn standings(data: &Data, guild: GuildId) -> Vec<Standing> {
    data.queue(guild)
        .entries()
        .iter()
        .map(|e| e.standing)
        .collect()
}

#[tokio::test]
async fn a_snapshot_of_v0_65_0_starts_a_queue_for_everyone() {
    let store = Arc::new(Store::default());
    let new = process(&store);
    resume(&new, HERE, &old_snapshot()).await;
    assert_eq!(titles(&new, HERE), ["b0", "b1", "a0"]);
    assert_eq!(standings(&new, HERE), [Standing::Own; 3]);
    for who in [ANN, BOB] {
        let (there, id) = active(&new, who).await.expect("a queue");
        assert_eq!(there, HERE);
        assert_eq!(shelf(&new, who).await.came_back(), Some(id));
    }
    once(&new, &["b0", "b1", "a0"]).await;
}

#[tokio::test]
async fn a_snapshot_of_v0_65_0_leaves_an_image_when_the_slot_is_busy() {
    let store = Arc::new(Store::default());
    let new = process(&store);
    play(&new, BOB, THERE, &["x"]).await;
    resume(&new, HERE, &old_snapshot()).await;
    let image = Standing::Image { locked: false };
    assert_eq!(standings(&new, HERE), [image, image, Standing::Own]);
    assert_eq!(active(&new, BOB).await.map(|a| a.0), Some(THERE));
    once(&new, &["b0", "b1", "a0", "x"]).await;
}

#[tokio::test]
async fn a_snapshot_of_v0_65_0_leaves_images_when_no_shelf_can_be_read() {
    let store = Arc::new(Store::default());
    store.unreadable.store(true, Ordering::SeqCst);
    let new = process(&store);
    resume(&new, HERE, &old_snapshot()).await;
    assert_eq!(titles(&new, HERE), ["b0", "b1", "a0"]);
    assert_eq!(
        standings(&new, HERE),
        [Standing::Image { locked: false }; 3]
    );
}

#[tokio::test(start_paused = true)]
async fn a_shelf_that_cannot_be_read_keeps_its_queue_out_of_the_room() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let snapshot = shut_down(&old, HERE).await;
    let new = process(&store);
    store.unreadable.store(true, Ordering::SeqCst);
    resume(&new, HERE, &snapshot).await;
    assert!(
        titles(&new, HERE).is_empty(),
        "the one playing is the shelf's too"
    );
    store.unreadable.store(false, Ordering::SeqCst);
    // A read that failed is not tried again at once.
    tokio::time::sleep(Duration::from_secs(30)).await;
    once(&new, &ALL).await;
}

#[tokio::test]
async fn a_queue_the_store_never_had_comes_back_from_the_rows() {
    let old = three_playing(&Arc::new(Store::default())).await;
    let snapshot = shut_down(&old, HERE).await;
    let new = process(&Arc::new(Store::default()));
    resume(&new, HERE, &snapshot).await;
    assert_eq!(titles(&new, HERE), ALL);
    assert_eq!(active(&new, ANN).await.map(|a| a.0), Some(HERE));
    once(&new, &ALL).await;
}

/// A queue with only the song that is playing is stored with no songs, and so
/// is not read back. Its owner still gets a queue, so that they are timed.
#[tokio::test]
async fn an_owner_with_only_the_song_playing_has_a_queue_again() {
    let store = Arc::new(Store::default());
    let old = process(&store);
    play(&old, ANN, HERE, &["a0"]).await;
    let snapshot = shut_down(&old, HERE).await;
    let new = process(&store);
    resume(&new, HERE, &snapshot).await;
    assert_eq!(active(&new, ANN).await.map(|a| a.0), Some(HERE));
    once(&new, &["a0"]).await;
}

#[tokio::test]
async fn an_unknown_row_is_left_to_the_shelf_and_one_beside_is_an_image() {
    let store = Arc::new(Store::default());
    let new = process(&store);
    let mut snapshot = old_snapshot();
    snapshot.tracks[0].note = QueueNote::Unknown;
    snapshot.tracks[1].note = QueueNote::Unknown;
    snapshot.tracks[2].note = QueueNote::Beside;
    resume(&new, HERE, &snapshot).await;
    assert_eq!(titles(&new, HERE), ["a0"]);
    assert_eq!(standings(&new, HERE), [Standing::Image { locked: false }]);
    assert_eq!(active(&new, ANN).await, None);
    assert_eq!(active(&new, BOB).await, None);
}

#[tokio::test]
async fn a_crash_leaves_everyone_parked_with_the_songs_last_written() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    // What the keeper had written, the song playing too.
    shelf_shutdown(&old, Duration::from_secs(1)).await;
    let new = process(&store);
    once(&new, &ALL).await;
}

/// Without a database a restart is as it was.
#[tokio::test]
async fn without_shelves_everything_goes_back_as_theirs() {
    let data = Data::default();
    let mut snapshot = old_snapshot();
    snapshot.tracks[1].note = QueueNote::Unknown;
    snapshot.tracks[2].queue = Some(uuid::Uuid::from_u128(1));
    resume(&data, HERE, &snapshot).await;
    assert_eq!(titles(&data, HERE), ["b0", "b1", "a0"]);
}

#[tokio::test]
async fn a_bot_that_left_during_the_resume_saves_what_was_put_back() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let mut snapshot = shut_down(&old, HERE).await;
    snapshot.position_ms = 61_000;
    let new = process(&store);
    restore(&new, HERE, &snapshot, |_, _| async {
        let by = Actor::bot(BotReason::Kicked);
        new.queues.discard(HERE, &by, None);
        SeekOutcome::Done
    })
    .await
    .unwrap();
    settle_tasks().await;
    assert_eq!(parked(&new, ANN).await, ["a0", "a1"]);
    assert_eq!(parked(&new, BOB).await, ["b0", "b1", "b2"]);
    assert_eq!(parked(&new, CAT).await, ["c0"]);
}

/// Two rooms with the same owners, listed in opposite orders.
#[tokio::test]
async fn two_rooms_sharing_owners_resume_at_once() {
    let store = Arc::new(Store::default());
    let new = process(&store);
    let there = {
        let mut s = old_snapshot();
        s.guild_id = THERE.get() as i64;
        s.tracks.reverse();
        s
    };
    let here = old_snapshot();
    let both = async {
        tokio::join!(resume(&new, HERE, &here), resume(&new, THERE, &there));
    };
    tokio::time::timeout(Duration::from_secs(5), both)
        .await
        .expect("no deadlock");
    let image = Standing::Image { locked: false };
    for (who, songs) in [(ANN, 1), (BOB, 2)] {
        // Theirs in the room their queue is active in, an image in the other.
        let own_in = active(&new, who).await.expect("a queue").0;
        for guild in [HERE, THERE] {
            let theirs: Vec<Standing> = new
                .queue(guild)
                .entries()
                .iter()
                .filter(|e| e.requester_id() == Some(who))
                .map(|e| e.standing)
                .collect();
            let expected = if guild == own_in {
                Standing::Own
            } else {
                image
            };
            assert_eq!(theirs, vec![expected; songs], "{who} in {guild}");
        }
    }
}

/// What is bought for a room, and a copy left in one, is the room's: whatever
/// its requester did with their queue.
#[tokio::test]
async fn bought_and_image_rows_go_back_when_their_requester_has_left() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let mut snapshot = shut_down(&old, HERE).await;
    for (name, standing) in [("paid", Standing::Bought), ("copy", image())] {
        let mut row = snapshot.tracks[1].clone();
        row.url = format!("https://www.youtube.com/watch?v={name}");
        row.title = Some(name.to_owned());
        row.standing = standing;
        row.queue = None;
        snapshot.tracks.push(row);
    }
    let new = process(&store);
    bring(&new, THERE).await;
    settle_tasks().await;
    resume(&new, HERE, &snapshot).await;
    assert_eq!(titles(&new, HERE), ["a0", "a1", "c0", "paid", "copy"]);
    assert_eq!(standings(&new, HERE)[3..], [Standing::Bought, image()]);
}

fn image() -> Standing {
    Standing::Image { locked: false }
}

/// A server that stays busy holds nobody's shelf for long.
#[tokio::test(start_paused = true)]
async fn a_resume_whose_lease_never_comes_gives_up_and_changes_nothing() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let snapshot = shut_down(&old, HERE).await;
    let new = process(&store);
    let before = shelf(&new, ANN).await;
    let stuck = new
        .lock_queue(HERE, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
        .await
        .unwrap();
    let restored = restore(&new, HERE, &snapshot, |_, _| async { SeekOutcome::Done });
    let restored = tokio::time::timeout(Duration::from_secs(60), restored)
        .await
        .expect("the wait is bounded");
    assert!(restored.is_err());
    assert_eq!(new.slots.peek(ANN), Some(before), "let go, as it was");
    drop(stuck);
    assert!(titles(&new, HERE).is_empty());
}

/// Shutdown writes what was taken out of a list without the door knowing.
#[tokio::test]
async fn shutting_down_notes_a_song_taken_out_past_the_door() {
    let store = Arc::new(Store::default());
    let data = process(&store);
    play(&data, ANN, HERE, &["a0", "a1", "a2"]).await;
    let guard = data
        .lock_queue(HERE, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
        .await
        .unwrap();
    let a1 = guard.queue().entries()[1].id;
    assert!(queue::remove_by_id(&guard, a1).await);
    drop(guard);
    shelf_shutdown(&data, Duration::from_secs(1)).await;
    assert_eq!(parked(&process(&store), ANN).await, ["a0", "a2"]);
}

/// Shutdown writes again what the store would not take.
#[tokio::test]
async fn shutting_down_writes_a_shelf_whose_save_failed() {
    let store = Arc::new(Store::default());
    let data = process(&store);
    play(&data, ANN, HERE, &["a0", "a1"]).await;
    store.inner.fail_next_save();
    play(&data, ANN, HERE, &["a2"]).await;
    assert_eq!(
        parked(&process(&store), ANN).await,
        ["a0", "a1"],
        "not stored"
    );
    shelf_shutdown(&data, Duration::from_secs(1)).await;
    assert_eq!(parked(&process(&store), ANN).await, ["a0", "a1", "a2"]);
}

#[tokio::test(start_paused = true)]
async fn a_shelf_being_written_still_says_its_queue() {
    let store = Arc::new(Store::default());
    let data = three_playing(&store).await;
    let id = active(&data, ANN).await.expect("active").1;
    store.hanging.store(true, Ordering::SeqCst);
    let mut slot = data.slots.open(ANN).await.unwrap();
    let write = tokio::spawn(async move { slot.commit().await });
    settle_tasks().await;
    assert_eq!(data.slots.peek(ANN), None, "held");
    let snapshot = snapshot_call(&data, HERE, VC).await.expect("a queue");
    assert_eq!(snapshot.tracks[2].queue, Some(id));
    write.abort();
}

#[tokio::test(start_paused = true)]
async fn a_room_whose_lease_is_held_is_still_written_down() {
    let store = Arc::new(Store::default());
    let data = three_playing(&store).await;
    // CAT's queue leaves the list: its song is in no active queue.
    let mut slot = data.slots.open(CAT).await.unwrap();
    slot.park(vec![Default::default()]).unwrap();
    assert!(slot.commit().await);
    drop(slot);
    let notes = async |data: &Data| {
        let snapshot = snapshot_call(data, HERE, VC).await.expect("a queue");
        let row = |t: &SnapshotTrack| (t.queue.is_some(), t.note);
        snapshot.tracks.iter().map(row).collect::<Vec<_>>()
    };
    let (yes, unsaid) = ((true, QueueNote::Unsaid), (false, QueueNote::Unsaid));
    assert_eq!(
        notes(&data).await,
        [yes, yes, yes, yes, (false, QueueNote::Beside), yes]
    );
    let lease = data
        .lock_queue(HERE, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
        .await
        .unwrap();
    assert_eq!(
        notes(&data).await,
        [yes, yes, yes, yes, (false, QueueNote::Unknown), yes]
    );
    drop(lease);
    // A requester whose shelf was never read has nothing on one.
    let other = process(&store);
    let guard = other
        .lock_queue(HERE, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
        .await
        .unwrap();
    queue::enqueue_resolved_tracks_back(
        &guard,
        &crate::music::ops::test_support::turn(crack_music::music::view::Requester::User(ANN)),
        vec![track("a0", ANN)],
        reqwest::Client::new(),
    )
    .await
    .unwrap();
    drop(guard);
    assert_eq!(notes(&other).await, [unsaid]);
    let _lease = other
        .lock_queue(HERE, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
        .await
        .unwrap();
    assert_eq!(
        notes(&other).await,
        [unsaid],
        "the lease makes no difference"
    );
}

/// ANN is in the bot's channel until she leaves.
#[derive(Default)]
struct Room {
    left: AtomicBool,
}

impl Listeners for Room {
    fn of(&self, _: GuildId) -> Option<HashSet<UserId>> {
        let here = !self.left.load(Ordering::SeqCst);
        Some(here.then_some(ANN).into_iter().collect())
    }
}

#[tokio::test(start_paused = true)]
async fn once_shutting_down_the_keeper_saves_nobody() {
    let store = Arc::new(Store::default());
    let data = process(&store);
    play(&data, ANN, HERE, &["a0", "a1"]).await;
    let room = Arc::new(Room::default());
    let mut keeper = Keeper::new(data.music_data(), room.clone());
    keeper.tick(tokio::time::Instant::now()).await;
    room.left.store(true, Ordering::SeqCst);
    keeper.tick(tokio::time::Instant::now()).await;
    shelf_shutdown(&data, Duration::from_secs(1)).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    keeper.tick(tokio::time::Instant::now()).await;
    assert_eq!(active(&data, ANN).await.map(|a| a.0), Some(HERE));
}

/// During a game the list is the game's: nothing in it says a queue is used up.
#[tokio::test]
async fn shutting_down_during_a_game_retires_nothing() {
    let store = Arc::new(Store::default());
    let data = process(&store);
    play(&data, ANN, HERE, &["a0", "a1"]).await;
    let was = active(&data, ANN).await;
    data.music_data()
        .claim_playback(HERE, PlaybackOwner::Game)
        .unwrap();
    let by = Actor::bot(BotReason::Kicked);
    data.queues.discard(HERE, &by, None);
    shelf_shutdown(&data, Duration::from_secs(1)).await;
    assert_eq!(active(&data, ANN).await, was);
}

/// A shelf the store never takes.
#[tokio::test(start_paused = true)]
async fn a_store_that_hangs_does_not_hang_the_shutdown() {
    let store = Arc::new(Store::default());
    let data = three_playing(&store).await;
    store.hanging.store(true, Ordering::SeqCst);
    let mut slot = data.slots.open(ANN).await.unwrap();
    assert!(!slot.commit().await);
    drop(slot);
    let both = async {
        shelf_shutdown(&data, Duration::from_secs(1)).await;
        queue_shutdown(&data, Duration::from_secs(3)).await;
    };
    tokio::time::timeout(Duration::from_secs(2), both)
        .await
        .expect("bounded");
}

/// Everything written down is on the shelves already, and nothing plays.
#[tokio::test]
async fn a_resume_that_puts_nothing_back_says_nothing() {
    let store = Arc::new(Store::default());
    let old = process(&store);
    play(&old, ANN, HERE, &["a0", "a1"]).await;
    let mut snapshot = shut_down(&old, HERE).await;
    // There is somewhere to say it.
    snapshot.text_channel_id = Some(20);
    snapshot.tracks.remove(0);
    for row in &mut snapshot.tracks {
        row.queue = None;
        row.note = QueueNote::Unknown;
    }
    let new = process(&store);
    let put_back = restore(&new, HERE, &snapshot, |_, _| async { SeekOutcome::Done })
        .await
        .unwrap();
    assert_eq!(put_back, 0);
    let transport = FakeTransport::default();
    let anchor = announce_resumed(&new, &transport, HERE, &snapshot, put_back).await;
    assert_eq!(anchor, None);
    assert!(transport.ops().is_empty());
}

// ---- the song that is playing ----

/// Seek and repeat are the first row's: with that one gone to its owner's
/// queue elsewhere, the next starts from the top.
#[tokio::test]
async fn a_first_row_left_out_lends_its_place_to_nobody() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let mut snapshot = shut_down(&old, HERE).await;
    snapshot.position_ms = 61_000;
    snapshot.looping = true;
    let new = process(&store);
    bring(&new, THERE).await;
    settle_tasks().await;
    let asked = AtomicBool::new(false);
    restore(&new, HERE, &snapshot, |_, _| {
        asked.store(true, Ordering::SeqCst);
        async { SeekOutcome::Done }
    })
    .await
    .expect("restored");
    assert_eq!(titles(&new, HERE), ["a0", "a1", "c0"]);
    assert!(!asked.load(Ordering::SeqCst));
    assert!(!new.queue(HERE).looping());
}

#[tokio::test]
async fn a_waiting_song_keeps_where_it_is_to_start() {
    let store = Arc::new(Store::default());
    let old = three_playing(&store).await;
    let mut snapshot = shut_down(&old, HERE).await;
    assert!(snapshot.tracks.iter().all(|t| t.start_at_ms.is_none()));
    snapshot.tracks[1].start_at_ms = Some(70_000);
    snapshot.tracks[2].start_at_ms = Some(500_000);
    let new = process(&store);
    resume(&new, HERE, &snapshot).await;
    let places: Vec<_> = new
        .queue(HERE)
        .entries()
        .iter()
        .map(|e| e.start_at)
        .collect();
    let secs = Some(Duration::from_secs(70));
    // Past the song's end, a place is no place.
    assert_eq!(places, [None, secs, None, None, None, None]);
    let again = shut_down(&new, HERE).await;
    assert_eq!(again.tracks[1].start_at_ms, Some(70_000));
}

/// Put a clock position on the song playing in [`HERE`].
async fn seek(data: &Data, secs: u64) {
    let queue = data.queue(HERE);
    let id = queue.current().expect("plays").id;
    queue::seek_current(&queue, id, Duration::from_secs(secs)).await;
}

/// The shelf keeps the playing song with its place; in its last seconds it is
/// the rows alone that have it, and it comes back once.
#[tokio::test]
async fn the_song_playing_is_noted_with_its_place() {
    for (into, kept) in [(61, true), (195, false)] {
        let store = Arc::new(Store::default());
        let old = process(&store);
        play(&old, ANN, HERE, &["a0", "a1"]).await;
        seek(&old, into).await;
        let snapshot = shut_down(&old, HERE).await;
        let crashed = process(&store);
        let songs: &[&str] = if kept { &["a0", "a1"] } else { &["a1"] };
        assert_eq!(parked(&crashed, ANN).await, songs);
        let new = process(&store);
        resume(&new, HERE, &snapshot).await;
        assert_eq!(titles(&new, HERE), ["a0", "a1"]);
        once(&new, &["a0", "a1"]).await;
    }
}

/// A song that was finishing in the room goes back into it, and is not of the
/// queue it was left out of.
#[tokio::test(start_paused = true)]
async fn a_finishing_song_goes_back_into_its_room_and_is_not_fetched() {
    for names in [&["a0"][..], &["a0", "a1"]] {
        let store = Arc::new(Store::default());
        let old = process(&store);
        play(&old, ANN, HERE, names).await;
        let room = Arc::new(Room::default());
        let mut keeper = Keeper::new(old.music_data(), room.clone());
        keeper.tick(tokio::time::Instant::now()).await;
        room.left.store(true, Ordering::SeqCst);
        keeper.tick(tokio::time::Instant::now()).await;
        tokio::time::advance(Duration::from_secs(120)).await;
        keeper.tick(tokio::time::Instant::now()).await;
        settle_tasks().await;
        assert_eq!(active(&old, ANN).await, None);
        let snapshot = shut_down(&old, HERE).await;
        let new = process(&store);
        assert_eq!(parked(&new, ANN).await, names[1..]);
        assert_eq!(shelf(&new, ANN).await.queues().count(), names.len() - 1);
        resume(&new, HERE, &snapshot).await;
        // The room's copy of the queue, the finishing song one of it.
        assert_eq!(titles(&new, HERE), names);
        assert_eq!(standings(&new, HERE), vec![image(); names.len()]);
        assert_eq!(shelf(&new, ANN).await.finishing(), None);
        assert_eq!(parked(&new, ANN).await, names[1..]);
    }
}
