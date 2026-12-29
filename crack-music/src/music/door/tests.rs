use super::{adding, bring, settle, Brought, Entered};
use crate::{
    music::{
        audit::Actor,
        guild_queue::{MovedMark, Place},
        held::held_of,
        lookup::ScriptedBackend,
        ops::{self, test_support::*, Filled},
        player::PlaySource,
        policy::{Rules, Sticky},
        queue::{self, new_track},
        resolver::Resolver,
        shelf::{MemoryShelfStore, Slots, StoredQueue, Whereabouts, QUEUE_LIMIT},
        view::{QueueEntry, Requester, Standing},
        MusicData, PlaybackOwner,
    },
    saved_song::SavedSong,
};
use crack_common::errors::CrackedError;
use crack_types::QueryType;
use serenity::all::{ChannelId, GuildId, UserId};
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
    assert!(entered.fell_off.is_empty());
    played(&data, ANN, HERE, "b").await;
    assert_eq!(titles(&data, HERE), ["a", "b"]);
    // "a" is playing: `b` is what waits.
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["b"])]);
    assert_eq!(
        stored(&store, ANN).await,
        [(Some(HERE), vec!["b".to_owned()])]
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
        [kept(Some(THERE), &[]), kept(None, &["a"])]
    );
}

/// Review focus: the queue moves, then the song is at its end; the song
/// playing where it was finishes there.
#[tokio::test]
async fn a_song_asked_for_elsewhere_brings_the_queue_and_follows_it() {
    for sticky in [Sticky::Off, Sticky::Always] {
        let (data, _) = world_with(QUEUE_LIMIT, sticky);
        for name in ["a0", "a1", "a2"] {
            played(&data, ANN, HERE, name).await;
        }
        let entered = played(&data, ANN, THERE, "x").await;
        assert_eq!((entered.brought, entered.stayed), (2, 0), "{sticky:?}");
        assert_eq!(titles(&data, THERE), ["a1", "a2", "x"], "{sticky:?}");
        assert_eq!(shelf(&data, ANN).await, [kept(Some(THERE), &["a2", "x"])]);
        let left = titles(&data, HERE);
        match sticky {
            Sticky::Off => assert_eq!(left, ["a0"]),
            Sticky::Always => {
                assert_eq!(left, ["a0", "a1", "a2"]);
                let image = Standing::Image { locked: false };
                assert!(entries(&data, HERE)[1..]
                    .iter()
                    .all(|e| e.standing == image));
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
    played(&data, BOB, THERE, "b1").await;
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
            count: 1,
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
    assert_eq!(there.len(), 1);
    assert_eq!(there[0].requester, Some(Requester::User(ANN)));
    assert_eq!(titles(&data, HERE), ["a0"]);
}

#[tokio::test]
async fn a_moved_song_that_cannot_be_found_gives_its_place_up() {
    let (data, _) = world();
    let data = scripted(data, ScriptedBackend::new().failing("gone"));
    played(&data, ANN, HERE, "a0").await;
    let _place = play_loading(&data, ANN, HERE, "gone").await;
    bring(&data, ANN, THERE, actor()).await.unwrap();
    until("the place", || entries(&data, THERE).is_empty()).await;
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
    assert_eq!(shelf(&data, ANN).await, [kept(None, &["c"])]);
    let one = Brought::Songs {
        count: 1,
        stayed: 0,
    };
    assert_eq!(ask(HERE).await.unwrap(), one);
    assert_eq!(titles(&data, HERE), ["b0", "c"]);
    assert_eq!(shelf(&data, ANN).await, [kept(Some(HERE), &["c"])]);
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
    let entered = played(&data, ANN, HERE, "b").await;
    assert!(entered.fell_off.is_empty());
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
    assert_eq!(kept_of(&slot.slot().unwrap().at), kept(Some(HERE), &["b"]));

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

#[tokio::test]
async fn a_queue_that_falls_off_is_reported() {
    let (data, _) = world();
    full_shelf(&data).await;
    let entered = played(&data, ANN, HERE, "x").await;
    let fallen: Vec<_> = entered.fell_off.iter().map(|q| kept_of(&q.at)).collect();
    assert_eq!(fallen, [kept(None, &["old"])]);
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
    let entered = adding(&data, ANN, HERE, actor(), async |_, _| Ok(()))
        .await
        .unwrap();
    assert!(entered.fell_off.is_empty());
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
    assert_eq!(titles(&data, THERE), ["a1"]);
    assert_eq!(shelf(&data, ANN).await, [kept(Some(THERE), &["a1"])]);
    assert_eq!(
        stored(&store, ANN).await,
        [(Some(THERE), vec!["a1".to_owned()])]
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
    until("the move", || titles(&data, THERE) == ["b0", "a1"]).await;
    let at = within("the shelf", shelf(&data, ANN)).await;
    assert_eq!(at, [kept(Some(THERE), &["a1"])]);
}

/// Review focus: the bot is kicked while a play in that server resolves. The
/// song and the queue end up in one place.
#[tokio::test]
async fn a_kick_while_a_song_resolves_leaves_nothing_behind() {
    let (data, _) = world();
    let place = play_loading(&data, ANN, HERE, "slow").await;
    data.queues.discard(HERE);
    let track = new_track(PlaySource::url(link("slow")), Some(titled("slow")), None);
    let filled = ops::fill(&data, actor(), place, track).await.unwrap();
    assert!(matches!(filled, Filled::Gone), "{filled:?}");
    assert!(entries(&data, HERE).is_empty());
    played(&data, ANN, THERE, "x").await;
    assert_eq!(shelf(&data, ANN).await, [kept(Some(THERE), &[])]);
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
