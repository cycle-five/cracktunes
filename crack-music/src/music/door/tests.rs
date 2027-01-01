mod emptied;
mod mine;
mod playing;

use super::{adding, bring, empty, look_up, make_room, nothing_to_bring, settle, Brought, Entered};
use crate::{
    music::{
        audit::Actor,
        guild_queue::{MovedMark, Place},
        held::held_of,
        lookup::{Lookup, ScriptedBackend},
        ops::{self, test_support::*, Filled},
        player::PlaySource,
        policy::{Emptied, Rules, Sticky},
        queue::{self, new_track},
        resolver::{Job, Kind, Resolver},
        shelf::{
            MemoryShelfStore, PersonQueue, Shelf, ShelfStore, Slots, StoredQueue, Whereabouts,
            QUEUE_LIMIT,
        },
        turn::Turn,
        view::{QueueEntry, Requester, Standing},
        voice::Voices,
        MusicData, PlaybackOwner,
    },
    saved_song::SavedSong,
};
use async_trait::async_trait;
use crack_common::errors::CrackedError;
use crack_types::QueryType;
use serenity::all::{ChannelId, GuildId, UserId};
use songbird::input::AuxMetadata;
use std::{future::Future, sync::Arc, time::Duration};
use uuid::Uuid;

const ANN: UserId = UserId::new(100);
const BOB: UserId = UserId::new(200);
const HERE: GuildId = GuildId::new(1);
const THERE: GuildId = GuildId::new(2);
const ROOM: ChannelId = ChannelId::new(5);
const SOON: Duration = Duration::from_millis(100);

fn world_with(limit: usize, sticky: Sticky) -> (MusicData, Arc<MemoryShelfStore>) {
    let store = Arc::new(MemoryShelfStore::default());
    let data = MusicData {
        slots: Slots::new(store.clone(), limit),
        rules: Rules {
            limit,
            sticky,
            ..Rules::default()
        },
        ..test_music_data_in(ROOM)
    };
    (data, store)
}

/// Songs go with their owner.
fn world() -> (MusicData, Arc<MemoryShelfStore>) {
    world_with(QUEUE_LIMIT, Sticky::Off)
}

fn actor() -> Actor {
    Actor::web(ANN, "test")
}

fn link(name: &str) -> String {
    format!("https://example.invalid/{name}")
}

/// `/play name` by `who` in `guild`, its track found at once.
async fn play(
    data: &MusicData,
    who: UserId,
    guild: GuildId,
    name: &str,
) -> Result<Entered<Uuid>, CrackedError> {
    let track = new_track(PlaySource::url(link(name)), Some(titled(name)), Some(who));
    adding(data, who, guild, actor(), async |guard, turn| {
        Ok(queue::enqueue_track_back(guard, turn, track).await.id)
    })
    .await
}

async fn played(data: &MusicData, who: UserId, guild: GuildId, name: &str) -> Entered<Uuid> {
    play(data, who, guild, name).await.expect("added")
}

fn entries(data: &MusicData, guild: GuildId) -> Vec<QueueEntry> {
    data.queues.get(guild).entries()
}

fn titles(data: &MusicData, guild: GuildId) -> Vec<String> {
    entries(data, guild)
        .iter()
        .map(|e| e.title().unwrap_or("…").to_owned())
        .collect()
}

fn song_titles(songs: &[SavedSong]) -> Vec<String> {
    songs.iter().filter_map(|s| s.metadata().title).collect()
}

/// A queue on a shelf: the server it is active in, and its songs.
type Kept = (Option<GuildId>, Vec<String>);

fn kept_of(at: &Whereabouts) -> Kept {
    match at {
        Whereabouts::Active { guild, last } => (Some(*guild), song_titles(last)),
        Whereabouts::Parked { songs, .. } => (None, song_titles(songs)),
    }
}

async fn shelf(data: &MusicData, who: UserId) -> Vec<Kept> {
    let slot = data.slots.open(who).await.expect("opens");
    slot.queues().map(|q| kept_of(&q.at)).collect()
}

/// The store's rows, once the writes left behind have happened.
async fn stored(store: &MemoryShelfStore, who: UserId) -> Vec<(Option<GuildId>, Vec<String>)> {
    tokio::task::yield_now().await;
    let row = |q: &StoredQueue| (q.guild_id, song_titles(&q.songs));
    store.stored(who).iter().map(row).collect()
}

fn kept(guild: Option<GuildId>, songs: &[&str]) -> Kept {
    (guild, songs.iter().map(|s| (*s).to_owned()).collect())
}

/// Park `who`'s queue with its songs in its server.
async fn parked(data: &MusicData, who: UserId) {
    let mut slot = data.slots.open(who).await.unwrap();
    crate::music::moves::save(data, &mut slot, actor(), None)
        .await
        .unwrap();
}

async fn within<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .unwrap_or_else(|_| panic!("{what}: stuck"))
}

#[tokio::test]
async fn a_first_song_starts_a_queue_and_the_next_joins_it() {
    let (data, store) = world();
    let entered = played(&data, ANN, HERE, "a").await;
    assert_eq!((entered.brought, entered.stayed), (0, 0));
    played(&data, ANN, HERE, "b").await;
    assert_eq!(titles(&data, HERE), ["a", "b"]);
    // "a" is playing, and is the queue's too.
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["a", "b"])]);
    assert_eq!(
        stored(&store, ANN).await,
        [(Some(HERE), vec!["a".to_owned(), "b".to_owned()])]
    );
    let requester = entries(&data, HERE)[1].requester;
    assert_eq!(requester, Some(Requester::User(ANN)));
}

#[tokio::test]
async fn a_parked_queue_moves_back_when_songs_are_asked_for() {
    let (data, _) = world();
    played(&data, BOB, HERE, "b0").await;
    played(&data, ANN, HERE, "a").await;
    parked(&data, ANN).await;
    played(&data, ANN, THERE, "x").await;
    assert_eq!(titles(&data, THERE), ["x"]);
    assert_eq!(
        shelf(&data, ANN).await,
        [kept(Some(THERE), &["x"]), kept(None, &["a"])]
    );
}

/// Review focus: the queue moves, the playing song first; where a copy stays,
/// it plays on there.
#[tokio::test]
async fn a_song_asked_for_elsewhere_brings_the_queue_and_follows_it() {
    for sticky in [Sticky::Off, Sticky::Always] {
        let (data, _) = world_with(QUEUE_LIMIT, sticky);
        for name in ["a0", "a1", "a2"] {
            played(&data, ANN, HERE, name).await;
        }
        let entered = played(&data, ANN, THERE, "x").await;
        assert_eq!((entered.brought, entered.stayed), (3, 0), "{sticky:?}");
        assert_eq!(titles(&data, THERE), ["a0", "a1", "a2", "x"], "{sticky:?}");
        assert_eq!(
            shelf(&data, ANN).await,
            [kept(Some(THERE), &["a0", "a1", "a2", "x"])]
        );
        let left = titles(&data, HERE);
        match sticky {
            Sticky::Off => assert!(left.is_empty(), "{left:?}"),
            Sticky::Always => {
                assert_eq!(left, ["a0", "a1", "a2"]);
                let image = Standing::Image { locked: false };
                assert!(entries(&data, HERE).iter().all(|e| e.standing == image));
            },
        }
    }
}

/// Review focus: one queue, all songs, and neither waits for the other for
/// ever.
#[tokio::test]
async fn two_plays_at_once_in_two_servers_leave_one_queue_with_every_song() {
    let (data, _) = world();
    played(&data, BOB, HERE, "b0").await;
    played(&data, UserId::new(300), THERE, "c0").await;
    played(&data, ANN, HERE, "a").await;
    // Each server's lease held for a moment, so the two overlap.
    let here = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let release = async {
        tokio::time::sleep(SOON).await;
        drop(here);
    };
    let both = async {
        tokio::join!(
            played(&data, ANN, THERE, "x"),
            played(&data, ANN, HERE, "y"),
            release
        )
    };
    within("two plays", both).await;
    let at = shelf(&data, ANN).await;
    assert_eq!(at.len(), 1, "{at:?}");
    let (guild, _) = &at[0];
    let guild = guild.expect("active");
    let other = if guild == HERE { THERE } else { HERE };
    let mut here: Vec<_> = titles(&data, guild).split_off(1);
    here.sort();
    assert_eq!(here, ["a", "x", "y"]);
    assert_eq!(titles(&data, other).len(), 1);
}

/// A scripted resolver in place of the real one.
fn scripted(data: MusicData, script: ScriptedBackend) -> MusicData {
    MusicData {
        resolver: Resolver::new(4, Arc::new(script)),
        ..data
    }
}

/// A place held for `name` in `guild`, as `/play` holds one.
async fn play_loading(
    data: &MusicData,
    who: UserId,
    guild: GuildId,
    name: &str,
) -> crate::music::guild_queue::Reservation {
    let held = held_of(&QueryType::Keywords(name.to_owned()));
    adding(data, who, guild, actor(), async |guard, turn| {
        Ok(ops::reserve(guard, turn, held, Place::Back).await)
    })
    .await
    .expect("held")
    .value
}

async fn until(what: &str, ready: impl Fn() -> bool) {
    within(what, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_loading_place_that_moves_is_filled_in_the_new_server() {
    let (data, _) = world();
    let data = scripted(data, ScriptedBackend::new());
    played(&data, ANN, HERE, "a0").await;
    let place = play_loading(&data, ANN, HERE, "slow").await;
    let moved: MovedMark = place.moved();
    assert!(!moved.is_set());

    let brought = bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(
        brought,
        Brought::Songs {
            count: 2,
            stayed: 0
        }
    );
    assert!(moved.is_set());
    // The first lookup answers late, and is told where its place went.
    let late = new_track(PlaySource::url(link("late")), Some(titled("late")), None);
    let filled = ops::fill(&data, actor(), place, late).await.unwrap();
    assert!(matches!(filled, Filled::Moved), "{filled:?}");

    until("the lookup", || {
        entries(&data, THERE).iter().all(|e| !e.pending)
    })
    .await;
    let there = entries(&data, THERE);
    assert_eq!(there.len(), 2);
    assert_eq!(there[1].requester, Some(Requester::User(ANN)));
    assert!(titles(&data, HERE).is_empty());
}

#[tokio::test]
async fn a_moved_song_that_cannot_be_found_gives_its_place_up() {
    let (data, _) = world();
    let data = scripted(data, ScriptedBackend::new().failing("gone"));
    played(&data, ANN, HERE, "a0").await;
    let _place = play_loading(&data, ANN, HERE, "gone").await;
    bring(&data, ANN, THERE, actor()).await.unwrap();
    until("the place", || titles(&data, THERE) == ["a0"]).await;
}

#[tokio::test]
async fn an_empty_play_does_what_the_slot_asks_for() {
    let (data, _) = world();
    let ask = |guild| bring(&data, ANN, guild, actor());
    // No queue.
    assert_eq!(ask(HERE).await.unwrap(), Brought::Nothing);
    assert!(shelf(&data, ANN).await.is_empty());

    played(&data, BOB, HERE, "b0").await;
    played(&data, ANN, HERE, "a").await;
    played(&data, ANN, HERE, "c").await;
    // Active here.
    assert_eq!(ask(HERE).await.unwrap(), Brought::AlreadyHere);
    assert_eq!(titles(&data, HERE), ["b0", "a", "c"]);
    // Active elsewhere.
    let two = Brought::Songs {
        count: 2,
        stayed: 0,
    };
    assert_eq!(ask(THERE).await.unwrap(), two);
    assert_eq!(titles(&data, THERE), ["a", "c"]);
    assert_eq!(titles(&data, HERE), ["b0"]);
    // Parked.
    parked(&data, ANN).await;
    assert_eq!(shelf(&data, ANN).await, [kept(None, &["a", "c"])]);
    assert_eq!(ask(HERE).await.unwrap(), two);
    assert_eq!(titles(&data, HERE), ["b0", "a", "c"]);
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["a", "c"])]);
}

/// A parked queue with no songs, as a new one is.
#[tokio::test]
async fn an_empty_queue_brings_nothing() {
    let (data, _) = world();
    let mut slot = data.slots.open(ANN).await.unwrap();
    slot.create(Some("new".into())).unwrap();
    assert!(slot.commit().await);
    drop(slot);
    let brought = bring(&data, ANN, HERE, actor()).await.unwrap();
    assert_eq!(brought, Brought::Nothing);
    assert_eq!(shelf(&data, ANN).await, [kept(None, &[])]);
}

#[tokio::test]
async fn the_last_song_still_playing_keeps_its_queue() {
    let (data, _) = world();
    played(&data, ANN, HERE, "a").await;
    let before = data.slots.open(ANN).await.unwrap().slot().unwrap().id;
    played(&data, ANN, HERE, "b").await;
    let after = data.slots.open(ANN).await.unwrap().slot().unwrap().id;
    assert_eq!(before, after);
}

#[tokio::test]
async fn a_used_up_queue_is_retired_before_the_next_play() {
    let (data, _) = world();
    played(&data, ANN, HERE, "a").await;
    let before = data.slots.open(ANN).await.unwrap().slot().unwrap().id;
    let playing = entries(&data, HERE)[0].id;
    data.queues
        .fake_player(HERE)
        .finish(playing, Duration::from_secs(1));
    data.queues.get(HERE).settled().await;
    until("the song ends", || entries(&data, HERE).is_empty()).await;

    let mut slot = data.slots.open(ANN).await.unwrap();
    settle(&data, &mut slot);
    assert!(slot.slot().is_none());
    drop(slot);
    played(&data, ANN, HERE, "b").await;
    let slot = data.slots.open(ANN).await.unwrap();
    assert_eq!(slot.queues().count(), 1);
    assert_ne!(slot.slot().unwrap().id, before);
}

/// Songs someone else queued and the shop's are not the person's own.
#[tokio::test]
async fn settle_goes_by_who_asked_and_leaves_out_what_was_bought() {
    let (data, _) = world();
    played(&data, ANN, HERE, "a").await;
    played(&data, ANN, HERE, "b").await;
    // Moved into BOB's block: still ANN's.
    played(&data, BOB, HERE, "c").await;
    let guard = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let moved = ops::move_on(&guard, ops::Target::Index(1), 2).await;
    assert!(moved.is_ok());
    drop(guard);
    let mut slot = data.slots.open(ANN).await.unwrap();
    settle(&data, &mut slot);
    assert_eq!(
        kept_of(&slot.slot().unwrap().at),
        kept(Some(HERE), &["a", "b"])
    );

    let queue = data.queues.get(HERE);
    for entry in queue.entries() {
        if entry.requester == Some(Requester::User(ANN)) {
            queue.set_standing(entry.id, Standing::Bought);
        }
    }
    settle(&data, &mut slot);
    assert!(slot.slot().is_none(), "only bought songs are left");
}

#[tokio::test]
async fn a_game_or_no_connection_changes_nothing() {
    let (data, _) = world();
    played(&data, BOB, HERE, "b0").await;
    played(&data, ANN, HERE, "a").await;
    data.claim_playback(THERE, PlaybackOwner::Game).unwrap();
    let refused = play(&data, ANN, THERE, "x").await.unwrap_err();
    assert!(matches!(refused, CrackedError::GameInProgress), "{refused}");
    let refused = bring(&data, ANN, THERE, actor()).await.unwrap_err();
    assert!(matches!(refused, CrackedError::GameInProgress), "{refused}");
    assert_eq!(titles(&data, HERE), ["b0", "a"]);
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["a"])]);

    // The same shelf, seen by a bot that is connected nowhere.
    let away = MusicData {
        slots: data.slots.clone(),
        queues: data.queues.clone(),
        ..test_music_data()
    };
    let refused = play(&away, ANN, THERE, "x").await.unwrap_err();
    assert!(matches!(refused, CrackedError::NotConnected), "{refused}");
    assert_eq!(titles(&data, HERE), ["b0", "a"]);
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["a"])]);
}

/// Two parked queues, the older about to fall off.
async fn full_shelf(data: &MusicData) {
    for name in ["old", "newer"] {
        played(data, BOB, HERE, "b").await;
        played(data, ANN, HERE, name).await;
        parked(data, ANN).await;
    }
}

fn fallen(queues: Vec<PersonQueue>) -> Vec<Kept> {
    queues.iter().map(|q| kept_of(&q.at)).collect()
}

/// A play starts its queue in front of the others and drops none: only a song
/// that was found makes room.
#[tokio::test]
async fn a_play_that_finds_nothing_costs_no_queue() {
    let (data, _) = world();
    full_shelf(&data).await;
    let before = shelf(&data, ANN).await;
    let place = play_loading(&data, ANN, HERE, "nowhere").await;
    assert_eq!(shelf(&data, ANN).await.len(), 3, "nothing is dropped yet");
    // Still being looked up: no reason to drop anything.
    assert!(make_room(&data, ANN).await.is_empty());
    assert_eq!(shelf(&data, ANN).await.len(), 3);

    ops::fail(place).await;
    assert!(make_room(&data, ANN).await.is_empty());
    assert_eq!(shelf(&data, ANN).await, before);
}

#[tokio::test]
async fn a_song_that_is_queued_makes_room() {
    let (data, store) = world();
    full_shelf(&data).await;
    played(&data, ANN, HERE, "x").await;
    assert_eq!(fallen(make_room(&data, ANN).await), [kept(None, &["old"])]);
    assert_eq!(shelf(&data, ANN).await.len(), 2);
    assert_eq!(stored(&store, ANN).await.len(), 2);
    assert!(make_room(&data, ANN).await.is_empty());
}

#[tokio::test]
async fn an_over_full_shelf_is_stored_and_read_back_whole() {
    let (data, store) = world();
    full_shelf(&data).await;
    let _place = play_loading(&data, ANN, HERE, "slow").await;
    assert_eq!(stored(&store, ANN).await.len(), 3);
    let again = Slots::new(store.clone(), QUEUE_LIMIT);
    let slot = again.open(ANN).await.unwrap();
    assert_eq!(slot.queues().count(), 3);
}

#[tokio::test]
async fn an_empty_queue_in_the_slot_is_the_one_that_starts() {
    let (data, _) = world();
    played(&data, BOB, HERE, "b0").await;
    played(&data, ANN, HERE, "old").await;
    parked(&data, ANN).await;
    let id = {
        let mut slot = data.slots.open(ANN).await.unwrap();
        let id = slot.create(Some("new".into())).unwrap().id;
        assert!(slot.commit().await);
        id
    };
    played(&data, ANN, HERE, "x").await;
    let slot = data.slots.open(ANN).await.unwrap();
    let first = slot.slot().unwrap();
    assert_eq!((first.id, first.name.as_deref()), (id, Some("new")));
    assert_eq!(slot.queues().count(), 2);
}

/// Only a song with seconds left is elsewhere: it stays, that queue is used
/// up, and the one behind it is what there is to bring.
#[tokio::test]
async fn a_queue_used_up_by_the_move_lets_the_next_one_be_brought() {
    let (data, _) = world();
    played(&data, BOB, HERE, "b0").await;
    played(&data, ANN, HERE, "old").await;
    parked(&data, ANN).await;
    let now = AuxMetadata {
        duration: Some(Duration::from_secs(200)),
        ..titled("now")
    };
    let track = new_track(PlaySource::url(link("now")), Some(now), Some(ANN));
    adding(&data, ANN, THERE, actor(), async |guard, turn| {
        queue::enqueue_track_back(guard, turn, track).await;
        Ok(())
    })
    .await
    .unwrap();
    let queue = data.queues.get(THERE);
    let id = queue.current().expect("plays").id;
    queue.seek(id, Duration::from_secs(195), None).await;
    let brought = bring(&data, ANN, HERE, actor()).await.unwrap();
    assert_eq!(
        brought,
        Brought::Songs {
            count: 1,
            stayed: 0
        }
    );
    assert_eq!(titles(&data, HERE), ["b0", "old"]);
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["old"])]);
}

/// An upload has no lasting link: it stays, and the person is told.
#[tokio::test]
async fn what_stays_behind_is_counted_even_when_nothing_comes() {
    let (data, _) = world();
    // The one playing is an upload too, and stays with the other.
    for name in ["u0", "u1"] {
        let upload = format!("https://cdn.discordapp.com/attachments/1/2/{name}.mp3");
        let track = new_track(PlaySource::url(upload), Some(titled(name)), None);
        adding(&data, ANN, HERE, actor(), async |guard, turn| {
            Ok(queue::enqueue_track_back(guard, turn, track).await.id)
        })
        .await
        .unwrap();
    }
    let brought = bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(
        brought,
        Brought::Songs {
            count: 0,
            stayed: 2
        }
    );
}

/// The bot leaves the target while the play waits for its lease.
#[tokio::test]
async fn a_bot_gone_by_the_time_of_the_lease_takes_nothing() {
    for moving in [true, false] {
        let (data, _) = world();
        played(&data, BOB, THERE, "b0").await;
        if moving {
            played(&data, ANN, HERE, "a0").await;
            played(&data, ANN, HERE, "a1").await;
        }
        let there = data
            .lock_queue(THERE, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let release = async {
            tokio::time::sleep(SOON).await;
            data.voices.move_offline(None);
            drop(there);
        };
        let (refused, ()) = within("the play", async {
            tokio::join!(play(&data, ANN, THERE, "x"), release)
        })
        .await;
        let refused = refused.unwrap_err();
        assert!(matches!(refused, CrackedError::NotConnected), "{refused}");
        assert_eq!(titles(&data, THERE), ["b0"], "moving: {moving}");
        let left = if moving {
            vec![kept(None, &["a0", "a1"])]
        } else {
            Vec::new()
        };
        assert_eq!(shelf(&data, ANN).await, left, "moving: {moving}");
    }
}

/// The bot is kicked and comes back while the play waits for its lease: the
/// old queue is saved from the list left behind, and the song starts a new one.
#[tokio::test]
async fn a_bot_that_left_and_came_back_while_the_lease_was_waited_for_loses_nothing() {
    let (data, _) = world();
    for name in ["a0", "a1"] {
        played(&data, ANN, HERE, name).await;
    }
    let held = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let kick = async {
        tokio::time::sleep(SOON).await;
        let by = Actor::bot(crate::music::audit::BotReason::Kicked);
        data.queues.discard(HERE, &by, None);
        drop(held);
    };
    let (entered, ()) = within("the play", async {
        tokio::join!(play(&data, ANN, HERE, "x"), kick)
    })
    .await;
    entered.expect("added");
    assert_eq!(titles(&data, HERE), ["x"]);
    assert_eq!(
        shelf(&data, ANN).await,
        [kept(Some(HERE), &["x"]), kept(None, &["a0", "a1"])]
    );
}

/// The kinds of the lookups under way, by label.
fn kinds(data: &MusicData) -> Vec<(String, Kind)> {
    let view = data.resolver.snapshot();
    let jobs = view.running.iter().chain(&view.waiting);
    let mut kinds: Vec<_> = jobs.map(|j| (j.job.label.clone(), j.job.kind)).collect();
    kinds.sort_by(|a, b| a.0.cmp(&b.0));
    kinds
}

fn hanging(n: usize) -> ScriptedBackend {
    (0..n).fold(ScriptedBackend::new(), |script, i| {
        script.hanging(&format!("q{i}"))
    })
}

/// Places for `q0..qn` in `guild`, as a move puts them down, and their lookup.
async fn put_and_look_up(data: &MusicData, guild: GuildId, n: usize) {
    let songs: Vec<SavedSong> = (0..n)
        .map(|i| SavedSong {
            track: Some(format!("q{i}")),
            ..SavedSong::default()
        })
        .collect();
    let guard = data
        .lock_queue(guild, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let put = queue::put_down(&guard, &Turn::own(ANN), "l", &songs).await;
    drop(guard);
    assert_eq!(put.loading.len(), n);
    look_up(data, put.loading);
}

async fn lookups(data: &MusicData, n: usize) {
    until("the lookups", || kinds(data).len() == n).await;
}

/// What plays soon is not left to wait as the rest is.
#[tokio::test]
async fn a_moved_place_that_plays_soon_is_looked_up_ahead_of_the_rest() {
    let (data, _) = world();
    let data = MusicData {
        resolver: Resolver::new(16, Arc::new(hanging(6))),
        ..data
    };
    put_and_look_up(&data, HERE, 6).await;
    lookups(&data, 6).await;
    let soon: Vec<bool> = kinds(&data).iter().map(|(_, k)| *k == Kind::List).collect();
    assert_eq!(soon, [true, true, true, true, false, false]);
}

/// A place that has come to the front while it waited as a fill is hurried.
#[tokio::test]
async fn a_moved_place_that_comes_to_play_is_hurried() {
    let (data, _) = world();
    let data = MusicData {
        resolver: Resolver::new(8, Arc::new(hanging(8))),
        ..data
    };
    // Other people's songs hold three of the eight slots.
    for name in ["x0", "x1", "x2"] {
        let resolver = data.resolver.clone();
        let job = Job {
            guild: THERE,
            owner: Requester::User(BOB),
            kind: Kind::Single,
            block: None,
            place: None,
            label: name.to_owned(),
        };
        let lookup = Lookup {
            query: QueryType::Keywords("q0".into()),
            starts_now: false,
        };
        tokio::spawn(async move { resolver.run(job, lookup).await });
    }
    lookups(&data, 3).await;
    put_and_look_up(&data, HERE, 8).await;
    // q0..q3 and one fill run; the other fills wait.
    lookups(&data, 11).await;
    let waits = |data: &MusicData| {
        let view = data.resolver.snapshot();
        view.waiting.iter().any(|j| j.job.label == "q7")
    };
    assert!(waits(&data), "{:?}", kinds(&data));
    let guard = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    for _ in 0..4 {
        let id = entries(&data, HERE)[0].id;
        assert!(queue::remove_by_id(&guard, id).await);
    }
    drop(guard);
    until("q7", || {
        kinds(&data).contains(&("q7".to_owned(), Kind::List))
    })
    .await;
}

#[tokio::test]
async fn stop_ends_the_lookups_of_a_move() {
    let (data, _) = world();
    let data = MusicData {
        resolver: Resolver::new(16, Arc::new(hanging(3))),
        ..data
    };
    put_and_look_up(&data, HERE, 3).await;
    lookups(&data, 3).await;
    let cx = ops::OpCx {
        data: data.clone(),
        ..cx_offline()
    };
    assert!(ops::stop(&cx).await.is_ok());
    tokio::time::sleep(SOON).await;
    assert!(kinds(&data).is_empty(), "{:?}", kinds(&data));
}

#[tokio::test]
async fn leave_ends_the_lookups_of_a_move() {
    let voices = Voices::new(songbird::Config::default());
    voices.register(HERE);
    let data = MusicData {
        resolver: Resolver::new(16, Arc::new(hanging(3))),
        ..test_music_data_on(voices)
    };
    put_and_look_up(&data, HERE, 3).await;
    lookups(&data, 3).await;
    let cx = ops::OpCx {
        data: data.clone(),
        ..cx_offline()
    };
    assert!(ops::leave(&cx).await.is_ok());
    tokio::time::sleep(SOON).await;
    assert!(kinds(&data).is_empty(), "{:?}", kinds(&data));
}

#[tokio::test]
async fn a_moved_place_removed_before_its_turn_is_never_looked_up() {
    let (data, _) = world();
    let script = Arc::new(
        ScriptedBackend::new()
            .delay("q0", SOON)
            .delay("q1", SOON)
            .delay("q2", SOON),
    );
    let data = MusicData {
        resolver: Resolver::new(1, script.clone()),
        ..data
    };
    put_and_look_up(&data, HERE, 3).await;
    lookups(&data, 1).await;
    let guard = data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let second = entries(&data, HERE)[1].id;
    assert!(queue::remove_by_id(&guard, second).await);
    drop(guard);
    until("the rest", || {
        entries(&data, HERE).iter().all(|e| !e.pending)
    })
    .await;
    assert_eq!(script.asked(), ["q0", "q2"]);
}

/// Loading the queue back ends its image: the places there went with the
/// queue, they were not removed.
#[tokio::test]
async fn a_loading_image_ended_by_the_load_counts_as_moved() {
    let (data, _) = world_with(QUEUE_LIMIT, Sticky::Always);
    let data = scripted(data, ScriptedBackend::new().hanging("slow"));
    played(&data, ANN, HERE, "a0").await;
    let place = play_loading(&data, ANN, HERE, "slow").await;
    let moved = place.moved();
    bring(&data, ANN, THERE, actor()).await.unwrap();
    assert!(!moved.is_set(), "a loose image keeps the place");
    bring(&data, ANN, HERE, actor()).await.unwrap();
    assert!(moved.is_set());
}

/// A store whose reads never come back.
struct Stuck;

#[async_trait]
impl ShelfStore for Stuck {
    async fn load(&self, _owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
        std::future::pending().await
    }

    async fn save(&self, _shelf: &Shelf) -> Result<(), CrackedError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_shelf_that_is_slow_to_read_does_not_stop_a_play() {
    let data = MusicData {
        slots: Slots::new(Arc::new(Stuck), QUEUE_LIMIT),
        ..test_music_data_in(ROOM)
    };
    let began = tokio::time::Instant::now();
    let played = tokio::time::timeout(Duration::from_secs(60), play(&data, ANN, HERE, "a")).await;
    assert!(played.expect("still waiting for the shelf").is_ok());
    assert_eq!(began.elapsed(), Duration::from_secs(5));
    assert_eq!(titles(&data, HERE), ["a"]);
}

#[tokio::test]
async fn a_failed_add_leaves_the_shelf_as_it_was() {
    let (data, store) = world();
    full_shelf(&data).await;
    let before = shelf(&data, ANN).await;
    let rows = stored(&store, ANN).await;
    let failed: Result<Entered<()>, _> = adding(&data, ANN, HERE, actor(), async |_, _| {
        Err(CrackedError::Other("no"))
    })
    .await;
    assert_eq!(failed.unwrap_err().to_string(), "no");
    assert_eq!(shelf(&data, ANN).await, before);
    assert_eq!(stored(&store, ANN).await, rows);

    // An add that puts nothing in starts nothing either.
    adding(&data, ANN, HERE, actor(), async |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!(shelf(&data, ANN).await, before);
}

#[tokio::test]
async fn a_move_stays_when_the_add_fails() {
    let (data, store) = world();
    played(&data, ANN, HERE, "a0").await;
    played(&data, ANN, HERE, "a1").await;
    let failed: Result<Entered<()>, _> = adding(&data, ANN, THERE, actor(), async |_, _| {
        Err(CrackedError::Other("no"))
    })
    .await;
    assert!(failed.is_err());
    assert_eq!(titles(&data, THERE), ["a0", "a1"]);
    assert_eq!(shelf(&data, ANN).await, [kept(Some(THERE), &["a0", "a1"])]);
    assert_eq!(
        stored(&store, ANN).await,
        [(Some(THERE), vec!["a0".to_owned(), "a1".to_owned()])]
    );
}

/// The command is dropped while the queue is on its way.
#[tokio::test]
async fn a_dropped_play_does_not_cut_a_move() {
    let (data, _) = world();
    played(&data, BOB, THERE, "b0").await;
    played(&data, ANN, HERE, "a0").await;
    played(&data, ANN, HERE, "a1").await;
    // The move saves, then waits for this lease.
    let there = data
        .lock_queue(THERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let waited = tokio::time::timeout(SOON, play(&data, ANN, THERE, "x")).await;
    assert!(waited.is_err(), "it did not wait for the lease");
    drop(there);
    until("the move", || titles(&data, THERE) == ["b0", "a0", "a1"]).await;
    let at = within("the shelf", shelf(&data, ANN)).await;
    assert_eq!(at, [kept(Some(THERE), &["a0", "a1"])]);
}

/// Review focus: the bot is kicked while a play in that server resolves. The
/// song and the queue end up in one place.
#[tokio::test]
async fn a_kick_while_a_song_resolves_leaves_nothing_behind() {
    let (data, _) = world();
    let place = play_loading(&data, ANN, HERE, "slow").await;
    data.queues.discard(
        HERE,
        &Actor::bot(crate::music::audit::BotReason::Kicked),
        None,
    );
    let track = new_track(PlaySource::url(link("slow")), Some(titled("slow")), None);
    let filled = ops::fill(&data, actor(), place, track).await.unwrap();
    assert!(matches!(filled, Filled::Gone), "{filled:?}");
    assert!(entries(&data, HERE).is_empty());
    played(&data, ANN, THERE, "x").await;
    assert_eq!(
        shelf(&data, ANN).await,
        [kept(Some(THERE), &["x"]), kept(None, &["slow"])]
    );
    assert_eq!(titles(&data, THERE), ["x"]);
}

#[tokio::test]
async fn without_a_database_songs_go_straight_in() {
    let data = MusicData {
        slots: Slots::default(),
        // Not connected, which only the door asks about.
        ..test_music_data()
    };
    let entered = played(&data, ANN, HERE, "a").await;
    assert_eq!(entered.brought, 0);
    played(&data, ANN, THERE, "x").await;
    assert_eq!(titles(&data, HERE), ["a"]);
    assert_eq!(titles(&data, THERE), ["x"]);
    let brought = bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(brought, Brought::Nothing);
}

#[tokio::test]
async fn a_shelf_that_cannot_be_read_does_not_stop_a_play() {
    let (data, store) = world();
    store.fail_next_load();
    played(&data, ANN, HERE, "a").await;
    assert_eq!(titles(&data, HERE), ["a"]);
    store.fail_next_load();
    assert!(bring(&data, BOB, HERE, actor()).await.is_err());
}

/// The read failed when the song was added: making room does not wait for the
/// database again.
#[tokio::test]
async fn a_shelf_that_is_not_in_memory_is_not_read_to_make_room() {
    let (data, store) = world();
    store.fail_next_load();
    played(&data, ANN, HERE, "a").await;
    assert!(data.slots.peek(ANN).is_none());
    assert!(make_room(&data, ANN).await.is_empty());
    assert!(data.slots.peek(ANN).is_none(), "the shelf was read");
}

/// Nobody waits for a database that is down, and what was changed meanwhile is
/// stored once it is back.
#[tokio::test(start_paused = true)]
async fn a_store_that_hangs_delays_no_play_stop_or_emptied_room() {
    let five: Vec<UserId> = (1..=5).map(|n| UserId::new(100 * n)).collect();
    for how in [Emptied::ByMember(ANN), Emptied::ByItself] {
        let (data, store) = world();
        for &who in &five {
            played(&data, who, HERE, "first").await;
        }
        store.hang_saves(true);
        let began = tokio::time::Instant::now();
        for &who in &five {
            played(&data, who, HERE, "a").await;
            // Its write is under way.
            tokio::time::sleep(Duration::from_millis(1)).await;
            played(&data, who, HERE, "b").await;
        }
        assert!(
            began.elapsed() < SOON,
            "a play waited: {:?}",
            began.elapsed()
        );
        let began = tokio::time::Instant::now();
        empty(
            &data,
            HERE,
            how,
            crate::music::policy::Playing::Saved,
            actor(),
        )
        .await;
        assert_eq!(began.elapsed(), Duration::ZERO, "{how:?} waited");

        store.hang_saves(false);
        assert_eq!(data.slots.flush().await, 0);
        for &who in &five[1..] {
            let rows = stored(&store, who).await;
            assert_eq!(rows.len(), 1, "{who}");
            assert_eq!(rows[0].0, None, "{who} is stored as saved");
            assert!(rows[0].1.ends_with(&["b".to_owned()]), "{who}: {rows:?}");
        }
    }
}

/// An empty `/play` can tell that there is nothing to bring before the bot
/// joins anybody, and tells from what is true now.
#[tokio::test]
async fn what_there_is_nothing_to_bring_for() {
    let (data, _) = world();
    let ask = |guild| nothing_to_bring(&data, ANN, guild);
    // No queue.
    assert_eq!(ask(HERE).await.unwrap(), Some(Brought::Nothing));
    // Playing here, or with songs waiting elsewhere or saved: something.
    played(&data, ANN, HERE, "a0").await;
    played(&data, ANN, HERE, "a1").await;
    assert_eq!(ask(HERE).await.unwrap(), None);
    assert_eq!(ask(THERE).await.unwrap(), None);
    parked(&data, ANN).await;
    assert_eq!(ask(THERE).await.unwrap(), None);

    // An empty queue in front of a saved one.
    crate::music::mine::create(&data, ANN, Some("new".into()))
        .await
        .unwrap();
    assert_eq!(ask(HERE).await.unwrap(), Some(Brought::EmptyInFront));
    let brought = bring(&data, ANN, HERE, actor()).await.unwrap();
    assert_eq!(brought, Brought::EmptyInFront);
}

/// The shelf says a queue plays in the other server; its songs have all gone.
#[tokio::test]
async fn a_queue_that_is_used_up_is_nothing_to_bring() {
    let (data, _) = world();
    played(&data, ANN, THERE, "a0").await;
    let guard = data
        .lock_queue(THERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let id = guard.queue().entries()[0].id;
    queue::remove_by_id(&guard, id).await;
    drop(guard);
    let nothing = nothing_to_bring(&data, ANN, HERE).await.unwrap();
    assert_eq!(nothing, Some(Brought::Nothing));
    assert!(shelf(&data, ANN).await.is_empty(), "retired");
}

/// The song that is playing goes along, so there is something to bring.
#[tokio::test]
async fn a_queue_with_only_the_playing_song_has_something_to_bring() {
    let (data, _) = world();
    played(&data, ANN, THERE, "a0").await;
    let nothing = nothing_to_bring(&data, ANN, HERE).await.unwrap();
    assert_eq!(nothing, None);
    assert_eq!(titles(&data, THERE), ["a0"]);
}
