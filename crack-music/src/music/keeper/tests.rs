use super::{listening, Keeper, Listeners};
use crate::{
    music::{
        audit::Actor,
        door, moves,
        ops::test_support::*,
        player::PlaySource,
        policy::{Rules, Sticky},
        queue::{self, new_track},
        shelf::{
            MemoryShelfStore, Shelf, ShelfStore, Slots, StoredQueue, Whereabouts, QUEUE_LIMIT,
        },
        view::{QueueEntry, Standing},
        MusicData, PlaybackOwner,
    },
    saved_song::SavedSong,
};
use async_trait::async_trait;
use crack_common::errors::CrackedError;
use serenity::all::{ChannelId, Guild, GuildId, UserId, VoiceState};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::time::{advance, Instant};

const ANN: UserId = UserId::new(100);
const BOB: UserId = UserId::new(200);
const ME: UserId = UserId::new(2);
const HERE: GuildId = GuildId::new(1);
const THERE: GuildId = GuildId::new(2);
const ROOM: ChannelId = ChannelId::new(5);

/// Who is in the bot's channel, as a test says. A server it says nothing of has
/// no answer.
#[derive(Default)]
struct Room(Mutex<HashMap<GuildId, HashSet<UserId>>>);

impl Room {
    fn holds(&self, guild: GuildId, who: &[UserId]) {
        self.0
            .lock()
            .unwrap()
            .insert(guild, who.iter().copied().collect());
    }

    fn unknown(&self, guild: GuildId) {
        self.0.lock().unwrap().remove(&guild);
    }
}

impl Listeners for Room {
    fn of(&self, guild: GuildId) -> Option<HashSet<UserId>> {
        self.0.lock().unwrap().get(&guild).cloned()
    }
}

/// A memory store that can be down.
#[derive(Default)]
struct Store {
    inner: MemoryShelfStore,
    down: AtomicBool,
    saves: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ShelfStore for Store {
    async fn load(&self, owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
        self.inner.load(owner).await
    }

    async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            self.inner.fail_next_save();
        }
        self.inner.save(shelf).await
    }
}

struct World {
    data: MusicData,
    store: Arc<Store>,
    room: Arc<Room>,
    keeper: Keeper,
}

fn world_with(sticky: Sticky) -> World {
    let store = Arc::new(Store::default());
    let data = MusicData {
        slots: Slots::new(store.clone(), QUEUE_LIMIT),
        rules: Rules {
            sticky,
            ..Rules::default()
        },
        ..test_music_data_in(ROOM)
    };
    let room = Arc::new(Room::default());
    let keeper = Keeper::new(data.clone(), room.clone());
    World {
        data,
        store,
        room,
        keeper,
    }
}

/// Songs go with their owner.
fn world() -> World {
    world_with(Sticky::Off)
}

fn actor() -> Actor {
    Actor::web(ANN, "test")
}

impl World {
    async fn play(&self, who: UserId, guild: GuildId, name: &str) {
        let url = format!("https://example.invalid/{name}");
        let track = new_track(PlaySource::url(url), Some(titled(name)), Some(who));
        door::adding(&self.data, who, guild, actor(), async |guard, turn| {
            queue::enqueue_track_back(guard, turn, track).await;
            Ok(())
        })
        .await
        .expect("added");
        settle_tasks().await;
    }

    /// One look, and the writes it leaves behind.
    async fn tick(&mut self) {
        self.keeper.tick(Instant::now()).await;
        settle_tasks().await;
    }

    /// `secs` later, one look.
    async fn after(&mut self, secs: u64) {
        advance(Duration::from_secs(secs)).await;
        self.tick().await;
    }

    fn entries(&self, guild: GuildId) -> Vec<QueueEntry> {
        self.data.queues.get(guild).entries()
    }

    fn titles(&self, guild: GuildId) -> Vec<String> {
        let title = |e: &QueueEntry| e.title().unwrap_or("…").to_owned();
        self.entries(guild).iter().map(title).collect()
    }

    /// The server `who`'s slot is active in.
    fn active_in(&self, who: UserId) -> Option<GuildId> {
        match self.data.slots.peek(who).expect("free").slot()?.at {
            Whereabouts::Active { guild, .. } => Some(guild),
            Whereabouts::Parked { .. } => None,
        }
    }

    /// The store's rows for `who`: where each is active, and its songs.
    fn stored(&self, who: UserId) -> Vec<(Option<GuildId>, Vec<String>)> {
        let titles = |songs: &[SavedSong]| {
            let title = |s: &SavedSong| s.metadata().title;
            songs.iter().filter_map(title).collect()
        };
        let row = |q: &StoredQueue| (q.guild_id, titles(&q.songs));
        self.store.inner.stored(who).iter().map(row).collect()
    }
}

/// Let the tasks left behind run.
async fn settle_tasks() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

fn kept(guild: Option<GuildId>, songs: &[&str]) -> (Option<GuildId>, Vec<String>) {
    (guild, songs.iter().map(|s| (*s).to_owned()).collect())
}

/// ANN's `a0` playing in [`HERE`], `a1` and `a2` waiting, and she is there.
async fn ann_playing(sticky: Sticky) -> World {
    let mut world = world_with(sticky);
    for name in ["a0", "a1", "a2"] {
        world.play(ANN, HERE, name).await;
    }
    world.room.holds(HERE, &[ANN]);
    world.tick().await;
    world
}

#[tokio::test(start_paused = true)]
async fn someone_back_within_two_minutes_keeps_their_queue() {
    let mut world = ann_playing(Sticky::Off).await;
    world.room.holds(HERE, &[]);
    world.after(10).await;
    world.after(110).await;
    world.room.holds(HERE, &[ANN]);
    world.after(10).await;
    world.after(600).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
    // The time starts over.
    world.room.holds(HERE, &[]);
    world.after(10).await;
    world.after(119).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
    assert_eq!(world.titles(HERE), ["a0", "a1", "a2"]);
}

#[tokio::test(start_paused = true)]
async fn two_minutes_away_saves_the_queue_and_the_song_playing_goes_on() {
    let mut world = ann_playing(Sticky::Off).await;
    world.room.holds(HERE, &[]);
    world.after(10).await;
    let playing = world.entries(HERE)[0].id;
    world.after(120).await;
    assert_eq!(world.active_in(ANN), None);
    assert_eq!(world.titles(HERE), ["a0"]);
    assert_eq!(world.entries(HERE)[0].id, playing);
    assert_eq!(world.stored(ANN), [kept(None, &["a1", "a2"])]);
}

#[tokio::test(start_paused = true)]
async fn a_sticky_queue_saved_leaves_a_loose_image_that_plays_on() {
    let mut world = ann_playing(Sticky::Always).await;
    world.room.holds(HERE, &[]);
    world.after(10).await;
    world.after(120).await;
    assert_eq!(world.active_in(ANN), None);
    assert_eq!(world.titles(HERE), ["a0", "a1", "a2"]);
    let image = Standing::Image { locked: false };
    let waiting = &world.entries(HERE)[1..];
    assert!(waiting.iter().all(|e| e.standing == image));
    assert_eq!(world.stored(ANN), [kept(None, &["a1", "a2"])]);
}

/// Someone who plays from outside voice is never timed.
#[tokio::test(start_paused = true)]
async fn someone_never_seen_is_never_timed() {
    let mut world = world();
    world.play(ANN, HERE, "a0").await;
    world.play(ANN, HERE, "a1").await;
    world.room.holds(HERE, &[BOB]);
    world.tick().await;
    world.after(3600).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
}

/// Seen in one server says nothing of the next.
#[tokio::test(start_paused = true)]
async fn a_queue_moved_from_outside_voice_is_not_timed() {
    let mut world = ann_playing(Sticky::Off).await;
    world.play(ANN, THERE, "x").await;
    world.room.holds(THERE, &[BOB]);
    world.after(10).await;
    world.after(600).await;
    assert_eq!(world.active_in(ANN), Some(THERE));
}

#[tokio::test(start_paused = true)]
async fn the_bot_moving_times_those_left_behind() {
    let mut world = ann_playing(Sticky::Off).await;
    world.play(BOB, HERE, "b0").await;
    world.play(BOB, HERE, "b1").await;
    world.room.holds(HERE, &[ANN, BOB]);
    world.tick().await;
    // The bot is now where only BOB is.
    world.room.holds(HERE, &[BOB]);
    world.after(10).await;
    world.after(120).await;
    assert_eq!(world.active_in(ANN), None);
    assert_eq!(world.active_in(BOB), Some(HERE));
}

#[tokio::test(start_paused = true)]
async fn no_answer_about_the_channel_changes_nothing_and_keeps_the_time() {
    let mut world = ann_playing(Sticky::Off).await;
    world.room.holds(HERE, &[]);
    world.after(10).await;
    world.room.unknown(HERE);
    world.after(600).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
    world.room.holds(HERE, &[]);
    world.after(10).await;
    assert_eq!(world.active_in(ANN), None);
}

#[tokio::test(start_paused = true)]
async fn a_game_changes_nothing_and_keeps_the_time() {
    let mut world = ann_playing(Sticky::Off).await;
    world.room.holds(HERE, &[]);
    world.after(10).await;
    let _ = world.data.claim_playback(HERE, PlaybackOwner::Game);
    world.after(600).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
    assert_eq!(world.titles(HERE), ["a0", "a1", "a2"]);
    world.data.release_playback(HERE);
    world.after(10).await;
    assert_eq!(world.active_in(ANN), None);
}

/// What a game does with the list is no sign that a queue is used up.
#[tokio::test(start_paused = true)]
async fn a_queue_is_not_retired_during_a_game() {
    let mut world = ann_playing(Sticky::Off).await;
    let _ = world.data.claim_playback(HERE, PlaybackOwner::Game);
    let by = crate::music::audit::Actor::bot(crate::music::audit::BotReason::Kicked);
    world.data.queues.discard(HERE, &by, None);
    world.after(10).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
}

#[tokio::test(start_paused = true)]
async fn a_held_shelf_is_skipped_and_done_the_next_time() {
    let mut world = ann_playing(Sticky::Off).await;
    world.room.holds(HERE, &[]);
    world.after(10).await;
    let held = world.data.slots.open(ANN).await.unwrap();
    advance(Duration::from_secs(120)).await;
    let tick = world.keeper.tick(Instant::now());
    tokio::time::timeout(Duration::from_secs(1), tick)
        .await
        .expect("waits for nobody");
    drop(held);
    assert_eq!(world.titles(HERE), ["a0", "a1", "a2"]);
    world.after(10).await;
    assert_eq!(world.active_in(ANN), None);
}

#[tokio::test(start_paused = true)]
async fn a_store_that_fails_is_written_later() {
    let mut world = ann_playing(Sticky::Off).await;
    let before = world.stored(ANN);
    world.store.down.store(true, Ordering::SeqCst);
    world.room.holds(HERE, &[]);
    world.after(10).await;
    world.after(120).await;
    assert_eq!(world.active_in(ANN), None, "memory has it");
    assert_eq!(world.stored(ANN), before);
    world.store.down.store(false, Ordering::SeqCst);
    world.after(10).await;
    assert_eq!(world.stored(ANN), [kept(None, &["a1", "a2"])]);
}

#[tokio::test(start_paused = true)]
async fn the_songs_last_known_are_written_at_most_every_thirty_seconds() {
    let mut world = world();
    world.play(ANN, HERE, "a0").await;
    world.play(ANN, HERE, "a1").await;
    let add = async |world: &World, name: &str| {
        let guard = world
            .data
            .lock_queue(HERE, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let url = format!("https://example.invalid/{name}");
        let track = new_track(PlaySource::url(url), Some(titled(name)), Some(ANN));
        let turn = crate::music::turn::Turn::own(ANN);
        queue::enqueue_track_back(&guard, &turn, track).await;
    };
    add(&world, "a2").await;
    world.tick().await;
    assert_eq!(world.stored(ANN), [kept(Some(HERE), &["a0", "a1", "a2"])]);
    add(&world, "a3").await;
    world.after(29).await;
    assert_eq!(world.stored(ANN), [kept(Some(HERE), &["a0", "a1", "a2"])]);
    world.after(1).await;
    assert_eq!(
        world.stored(ANN),
        [kept(Some(HERE), &["a0", "a1", "a2", "a3"])]
    );
}

#[tokio::test(start_paused = true)]
async fn a_store_that_keeps_failing_is_tried_less_and_less_often() {
    let mut world = world();
    world.store.down.store(true, Ordering::SeqCst);
    world.play(ANN, HERE, "a0").await;
    let before = world.store.saves.load(Ordering::SeqCst);
    // Ten minutes of looks.
    for _ in 0..60 {
        world.after(10).await;
    }
    let tries = world.store.saves.load(Ordering::SeqCst) - before;
    assert!((5..=10).contains(&tries), "{tries} tries");
    world.store.down.store(false, Ordering::SeqCst);
    for _ in 0..12 {
        world.after(10).await;
    }
    assert_eq!(world.stored(ANN).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_queue_whose_last_song_ended_is_retired_and_the_next_takes_the_slot() {
    let mut world = world();
    world.play(BOB, HERE, "b0").await;
    world.play(ANN, HERE, "old").await;
    let mut slot = world.data.slots.open(ANN).await.unwrap();
    moves::save(&world.data, &mut slot, actor(), None)
        .await
        .unwrap();
    drop(slot);
    world.play(ANN, THERE, "new").await;
    let playing = world.entries(THERE)[0].id;
    world
        .data
        .queues
        .fake_player(THERE)
        .finish(playing, Duration::from_secs(1));
    world.data.queues.get(THERE).settled().await;
    for _ in 0..100 {
        if world.entries(THERE).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(world.entries(THERE).is_empty());
    world.tick().await;
    let shelf = world.data.slots.peek(ANN).unwrap();
    assert_eq!(shelf.queues().count(), 1);
    assert_eq!(world.stored(ANN), [kept(None, &["old"])]);
    assert!(world.entries(THERE).is_empty(), "nothing starts");
}

/// A queue a restart put back: its owner was there, so their absence is timed.
#[tokio::test(start_paused = true)]
async fn an_owner_gone_after_a_restart_is_timed_from_the_first_look() {
    let mut world = ann_playing(Sticky::Off).await;
    // A new process: the rows, the list as it was, nothing seen yet.
    world.data.slots = Slots::new(world.store.clone(), QUEUE_LIMIT);
    world.keeper = Keeper::new(world.data.clone(), world.room.clone());
    let mut slot = world.data.slots.open(ANN).await.unwrap();
    let id = slot.slot().unwrap().id;
    assert!(slot.reactivate(id, HERE));
    slot.commit().await;
    drop(slot);
    world.room.holds(HERE, &[]);
    world.tick().await;
    world.after(119).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
    world.after(1).await;
    assert_eq!(world.active_in(ANN), None);
}

#[tokio::test(start_paused = true)]
async fn running_it_looks_every_ten_seconds() {
    let World {
        data, room, keeper, ..
    } = ann_playing(Sticky::Off).await;
    let ran = tokio::spawn(keeper.run());
    tokio::time::sleep(Duration::from_secs(1)).await;
    room.holds(HERE, &[]);
    // Seen gone at 10 s, so saved at 130 s.
    tokio::time::sleep(Duration::from_secs(128)).await;
    assert_eq!(data.queues.get(HERE).entries().len(), 3);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(data.queues.get(HERE).entries().len(), 1);
    ran.abort();
}

fn voice(user: UserId, channel: ChannelId) -> VoiceState {
    let json = format!(
        r#"{{"user_id":"{user}","channel_id":"{channel}","session_id":"s","deaf":false,
        "mute":false,"self_deaf":false,"self_mute":false,"self_video":false,
        "suppress":false,"request_to_speak_timestamp":null}}"#
    );
    serde_json::from_str(&json).expect("a voice state")
}

#[test]
fn the_listeners_are_those_in_the_bots_channel() {
    let other = ChannelId::new(6);
    let mut guild = Guild::default();
    guild.voice_states.insert(voice(ANN, ROOM));
    guild.voice_states.insert(voice(BOB, other));
    assert_eq!(listening(&guild, ME), None, "the bot is in no channel");
    guild.voice_states.insert(voice(ME, ROOM));
    assert_eq!(listening(&guild, ME), Some(HashSet::from([ANN, ME])));
}

/// The server's lease is never let go: nothing there is saved, and the others
/// are not held up.
#[tokio::test(start_paused = true)]
async fn a_stuck_server_does_not_stop_the_others() {
    let mut world = ann_playing(Sticky::Off).await;
    world.play(BOB, THERE, "b0").await;
    world.play(BOB, THERE, "b1").await;
    world.room.holds(THERE, &[BOB]);
    world.tick().await;
    world.room.holds(HERE, &[]);
    world.room.holds(THERE, &[]);
    world.after(10).await;
    let stuck = world
        .data
        .lock_queue(HERE, PlaybackOwner::Free, actor())
        .await
        .unwrap();
    advance(Duration::from_secs(120)).await;
    let tick = world.keeper.tick(Instant::now());
    tokio::time::timeout(Duration::from_secs(60), tick)
        .await
        .expect("the park is bounded");
    settle_tasks().await;
    assert_eq!(world.active_in(BOB), None);
    assert_eq!(world.active_in(ANN), Some(HERE));
    assert_eq!(world.titles(HERE), ["a0", "a1", "a2"], "nothing changed");
    drop(stuck);
    world.after(10).await;
    assert_eq!(world.active_in(ANN), None);
}

#[tokio::test(start_paused = true)]
async fn a_queue_that_moved_since_it_was_listed_is_not_timed_by_its_old_server() {
    let mut world = ann_playing(Sticky::Off).await;
    let id = world.data.slots.peek(ANN).unwrap().slot().unwrap().id;
    world.play(ANN, THERE, "x").await;
    world.room.holds(HERE, &[]);
    let mut rooms = HashMap::new();
    for _ in 0..2 {
        advance(Duration::from_secs(200)).await;
        world
            .keeper
            .look_at(ANN, HERE, id, Instant::now(), &mut rooms)
            .await
            .unwrap();
    }
    assert_eq!(world.active_in(ANN), Some(THERE));
}

/// Claims playback for a game as it answers about [`HERE`], so that the park
/// that follows is refused.
struct GameStarts {
    data: MusicData,
    room: Arc<Room>,
    armed: AtomicBool,
}

impl Listeners for GameStarts {
    fn of(&self, guild: GuildId) -> Option<HashSet<UserId>> {
        if guild == HERE && self.armed.load(Ordering::SeqCst) {
            let _ = self.data.claim_playback(HERE, PlaybackOwner::Game);
        }
        self.room.of(guild)
    }
}

#[tokio::test(start_paused = true)]
async fn one_persons_error_does_not_end_the_tick() {
    let mut world = world();
    // Eight who will be refused and eight who will not, so that whatever the
    // order, somebody comes after a refusal.
    let refused: Vec<UserId> = (1..=8).map(|n| UserId::new(1000 + n)).collect();
    let others: Vec<(UserId, GuildId)> = (1..=8)
        .map(|n| (UserId::new(2000 + n), GuildId::new(10 + n)))
        .collect();
    for &who in &refused {
        world.play(who, HERE, "r0").await;
        world.play(who, HERE, "r1").await;
    }
    world.room.holds(HERE, &refused);
    for &(who, guild) in &others {
        world.play(who, guild, "o0").await;
        world.play(who, guild, "o1").await;
        world.room.holds(guild, &[who]);
    }
    let listeners = Arc::new(GameStarts {
        data: world.data.clone(),
        room: world.room.clone(),
        armed: AtomicBool::new(false),
    });
    world.keeper = Keeper::new(world.data.clone(), listeners.clone());
    world.tick().await;
    world.room.holds(HERE, &[]);
    for &(_, guild) in &others {
        world.room.holds(guild, &[]);
    }
    world.after(10).await;
    listeners.armed.store(true, Ordering::SeqCst);
    world.after(120).await;
    for &(who, _) in &others {
        assert_eq!(world.active_in(who), None);
    }
    for &who in &refused {
        assert_eq!(world.active_in(who), Some(HERE));
    }
}

/// What was seen of a queue goes with it: back in the same server, its owner
/// has not been seen there.
#[tokio::test(start_paused = true)]
async fn what_was_seen_of_a_queue_that_moved_is_forgotten() {
    let mut world = ann_playing(Sticky::Off).await;
    let id = world.data.slots.peek(ANN).unwrap().slot().unwrap().id;
    world.room.holds(HERE, &[]);
    world.after(10).await;
    world.play(ANN, THERE, "x").await;
    world.after(10).await;
    // Back, from outside voice.
    world.play(ANN, HERE, "y").await;
    assert_eq!(world.data.slots.peek(ANN).unwrap().slot().unwrap().id, id);
    world.after(10).await;
    world.after(600).await;
    assert_eq!(world.active_in(ANN), Some(HERE));
}

/// Stops the clock as it is first asked who is listening, once armed.
struct Ending {
    data: MusicData,
    room: Arc<Room>,
    armed: AtomicBool,
}

impl Listeners for Ending {
    fn of(&self, guild: GuildId) -> Option<HashSet<UserId>> {
        if self.armed.load(Ordering::SeqCst) {
            self.data.slots.stop_the_clock();
        }
        self.room.of(guild)
    }
}

/// The shutdown may begin while a tick is under way.
#[tokio::test(start_paused = true)]
async fn a_tick_under_way_saves_nobody_more_once_the_clock_stops() {
    let mut world = world();
    let people: Vec<(UserId, GuildId)> = (1..=4)
        .map(|n| (UserId::new(1000 + n), GuildId::new(10 + n)))
        .collect();
    for &(who, guild) in &people {
        world.play(who, guild, "a0").await;
        world.play(who, guild, "a1").await;
        world.room.holds(guild, &[who]);
    }
    let listeners = Arc::new(Ending {
        data: world.data.clone(),
        room: world.room.clone(),
        armed: AtomicBool::new(false),
    });
    world.keeper = Keeper::new(world.data.clone(), listeners.clone());
    world.tick().await;
    for &(_, guild) in &people {
        world.room.holds(guild, &[]);
    }
    world.after(10).await;
    listeners.armed.store(true, Ordering::SeqCst);
    world.after(120).await;
    // Whoever was being looked at when it stopped, and no other.
    let saved = people.iter().filter(|p| world.active_in(p.0).is_none());
    assert_eq!(saved.count(), 1);
}

// ---- the song that is playing, after the two minutes ----

mod finishing {
    use super::*;
    use crate::music::{
        audit::BotReason,
        disconnect::disconnect,
        door::Brought,
        mine,
        ops::{self, OpCx},
        view::Requester,
    };
    use songbird::input::AuxMetadata;

    const fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// A song of 200 s.
    async fn song(world: &World, who: UserId, guild: GuildId, name: &str) {
        let meta = AuxMetadata {
            duration: Some(secs(200)),
            ..titled(name)
        };
        let url = format!("https://example.invalid/{name}");
        let track = new_track(PlaySource::url(url), Some(meta), Some(who));
        door::adding(&world.data, who, guild, actor(), async |guard, turn| {
            queue::enqueue_track_back(guard, turn, track).await;
            Ok(())
        })
        .await
        .expect("added");
        settle_tasks().await;
    }

    async fn seek(world: &World, guild: GuildId, to: u64) {
        let queue = world.data.queues.get(guild);
        let id = queue.current().expect("something plays").id;
        queue.seek(id, secs(to), None).await;
    }

    fn playing(world: &World, guild: GuildId) -> Option<(String, u64)> {
        let queue = world.data.queues.existing(guild)?;
        let (id, at) = queue.position()?;
        let entry = queue.entries().into_iter().find(|e| e.id == id)?;
        Some((entry.title()?.to_owned(), at.as_secs()))
    }

    fn at(name: &str, secs: u64) -> Option<(String, u64)> {
        Some((name.to_owned(), secs))
    }

    /// Ann's `names`, the first 60 s in, then Bob's `b0`; she has been gone
    /// for two minutes.
    async fn left(sticky: Sticky, names: &[&str]) -> World {
        let mut world = world_with(sticky);
        for name in names {
            song(&world, ANN, HERE, name).await;
        }
        song(&world, BOB, HERE, "b0").await;
        seek(&world, HERE, 60).await;
        world.room.holds(HERE, &[ANN, BOB]);
        world.tick().await;
        world.room.holds(HERE, &[BOB]);
        world.after(10).await;
        world.after(120).await;
        assert_eq!(world.active_in(ANN), None);
        assert_eq!(playing(&world, HERE), at(names[0], 60), "it plays on");
        world
    }

    async fn end_current(world: &World, guild: GuildId) {
        let queue = world.data.queues.get(guild);
        let id = queue.position().expect("plays").0;
        world.data.queues.fake_player(guild).finish(id, secs(200));
        queue.settled().await;
    }

    async fn bring(world: &World, guild: GuildId) -> Brought {
        let brought = door::bring(&world.data, ANN, guild, actor()).await;
        settle_tasks().await;
        brought.expect("brought")
    }

    async fn queues(world: &World) -> usize {
        let slot = world.data.slots.open(ANN).await.expect("opens");
        slot.queues().count()
    }

    #[tokio::test(start_paused = true)]
    async fn taken_before_it_ends_it_comes_from_where_it_is_then() {
        for sticky in [Sticky::Off, Sticky::Always] {
            let world = left(sticky, &["a0", "a1"]).await;
            seek(&world, HERE, 100).await;
            let brought = bring(&world, THERE).await;
            assert_eq!(
                brought,
                Brought::Songs {
                    count: 2,
                    stayed: 0
                }
            );
            assert_eq!(world.titles(THERE), ["a0", "a1"]);
            assert_eq!(playing(&world, THERE), at("a0", 97), "{sticky:?}");
            match sticky {
                Sticky::Off => assert_eq!(playing(&world, HERE), at("b0", 0)),
                Sticky::Always => assert_eq!(playing(&world, HERE), at("a0", 100)),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn taken_after_it_ended_only_the_rest_comes() {
        for sticky in [Sticky::Off, Sticky::Always] {
            let mut world = left(sticky, &["a0", "a1"]).await;
            end_current(&world, HERE).await;
            world.after(10).await;
            bring(&world, THERE).await;
            assert_eq!(world.titles(THERE), ["a1"], "{sticky:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_queue_with_nothing_else_is_kept_while_its_song_plays() {
        let mut world = left(Sticky::Off, &["a0"]).await;
        world.after(600).await;
        assert_eq!(queues(&world).await, 1);
        end_current(&world, HERE).await;
        world.after(10).await;
        assert_eq!(queues(&world).await, 0);
        assert!(world.stored(ANN).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_queue_with_nothing_else_can_still_be_taken() {
        let world = left(Sticky::Off, &["a0"]).await;
        assert_eq!(
            door::nothing_to_bring(&world.data, ANN, THERE)
                .await
                .unwrap(),
            None
        );
        bring(&world, THERE).await;
        assert_eq!(playing(&world, THERE), at("a0", 57));
        assert_eq!(playing(&world, HERE), at("b0", 0));
    }

    /// Back in the same room, nothing is cut and nothing is heard twice.
    #[tokio::test(start_paused = true)]
    async fn taken_back_to_the_room_it_plays_in_it_stays_the_current_song() {
        for sticky in [Sticky::Off, Sticky::Always] {
            for names in [&["a0"][..], &["a0", "a1"]] {
                let world = left(sticky, names).await;
                let current = world.entries(HERE)[0].id;
                seek(&world, HERE, 100).await;
                let brought = bring(&world, HERE).await;
                assert_eq!(
                    brought,
                    Brought::Songs {
                        count: names.len(),
                        stayed: 0
                    }
                );
                assert_eq!(playing(&world, HERE), at("a0", 100), "{sticky:?}");
                let now = world.entries(HERE);
                assert_eq!(now[0].id, current);
                assert_eq!(now[0].standing, Standing::Own);
                assert_eq!(now[0].requester, Some(Requester::User(ANN)));
                let mut want = vec!["a0", "b0"];
                want.extend(&names[1..]);
                assert_eq!(world.titles(HERE), want);
                assert_eq!(world.active_in(ANN), Some(HERE));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn taken_back_after_it_ended_the_rest_is_put_down() {
        let world = left(Sticky::Off, &["a0", "a1"]).await;
        end_current(&world, HERE).await;
        bring(&world, HERE).await;
        assert_eq!(world.titles(HERE), ["b0", "a1"]);
    }

    /// The room ends while the song is finishing: it is saved first, from
    /// where it was, unless its owner ended the room.
    #[tokio::test(start_paused = true)]
    async fn a_room_that_ends_meanwhile_saves_it_into_the_queue() {
        for sticky in [Sticky::Off, Sticky::Always] {
            for how in ["stop", "leave", "kick", "own stop"] {
                let world = left(sticky, &["a0", "a1"]).await;
                seek(&world, HERE, 90).await;
                let member = if how == "own stop" { ANN } else { BOB };
                let cx = OpCx {
                    data: world.data.clone(),
                    guild_id: HERE,
                    actor: Actor::web(member, "test"),
                    ..cx_offline()
                };
                match how {
                    "stop" | "own stop" => drop(ops::stop(&cx).await.expect("stopped")),
                    "leave" => drop(ops::leave(&cx).await.expect("left")),
                    _ => {
                        let by = Actor::bot(BotReason::Kicked);
                        disconnect(&world.data, HERE, by).await.expect("left");
                    },
                }
                settle_tasks().await;
                let songs: &[&str] = if how == "own stop" {
                    &["a1"]
                } else {
                    &["a0", "a1"]
                };
                assert_eq!(world.stored(ANN), [kept(None, songs)], "{how} {sticky:?}");
                let slot = world.data.slots.open(ANN).await.unwrap();
                let place = match slot.slot().map(|q| &q.at) {
                    Some(Whereabouts::Parked { songs, .. }) => songs[0].at.map(|at| at.as_secs()),
                    _ => panic!("not parked"),
                };
                drop(slot);
                assert_eq!(place, (how != "own stop").then_some(87), "{how}");
            }
        }
    }

    /// A new queue started elsewhere leaves the song to play out.
    #[tokio::test(start_paused = true)]
    async fn a_new_queue_forgets_the_finishing_song() {
        for names in [&["a0"][..], &["a0", "a1"]] {
            let world = left(Sticky::Off, names).await;
            song(&world, ANN, THERE, "x").await;
            assert_eq!(playing(&world, HERE), at("a0", 60));
            assert_eq!(world.titles(THERE), ["x"]);
            assert_eq!(queues(&world).await, names.len());
        }
    }

    /// And one started in the room where it plays takes it in.
    #[tokio::test(start_paused = true)]
    async fn a_new_queue_in_the_same_room_has_the_song_playing() {
        let world = left(Sticky::Off, &["a0", "a1"]).await;
        song(&world, ANN, HERE, "x").await;
        let shown = mine::show(&world.data, ANN).await.unwrap();
        assert_eq!(shown.queues().count(), 2);
        bring(&world, THERE).await;
        assert_eq!(world.titles(THERE), ["a0", "x"]);
    }

    #[tokio::test(start_paused = true)]
    async fn switching_away_forgets_it_and_drops_the_empty_queue() {
        let mut world = world();
        song(&world, ANN, THERE, "old").await;
        mine::save(&world.data, ANN, actor()).await.unwrap();
        mine::create(&world.data, ANN, None).await.unwrap();
        song(&world, ANN, HERE, "a0").await;
        world.room.holds(HERE, &[ANN]);
        world.tick().await;
        world.room.holds(HERE, &[]);
        world.after(10).await;
        world.after(120).await;
        assert_eq!(queues(&world).await, 2);
        let behind = {
            let slot = world.data.slots.open(ANN).await.unwrap();
            let id = slot.queues().nth(1).unwrap().id;
            id
        };
        mine::switch(&world.data, ANN, actor(), &behind.to_string())
            .await
            .unwrap();
        assert_eq!(queues(&world).await, 1);
    }

    /// The position of the songs last known changes all the time; the writes
    /// don't.
    #[tokio::test(start_paused = true)]
    async fn the_place_of_the_playing_song_is_written_every_thirty_seconds_at_most() {
        let mut world = world();
        song(&world, ANN, HERE, "a0").await;
        let id = world.entries(HERE)[0].id;
        world.data.queues.fake_player(HERE).playable(id);
        settle_tasks().await;
        let saves = || world.store.saves.load(Ordering::SeqCst);
        let before = saves();
        for _ in 0..6 {
            advance(secs(10)).await;
            world.keeper.tick(Instant::now()).await;
            settle_tasks().await;
        }
        let after = world.store.saves.load(Ordering::SeqCst);
        assert!((1..=2).contains(&(after - before)), "{}", after - before);
        // Nor do the owner's commands write a place that has moved a little.
        for _ in 0..5 {
            advance(secs(2)).await;
            mine::show(&world.data, ANN).await.unwrap();
            settle_tasks().await;
        }
        let shown = world.store.saves.load(Ordering::SeqCst);
        assert!(shown - after <= 1, "{}", shown - after);
        world.data.queues.get(HERE).set_paused(true);
        world.after(60).await;
        let paused = world.store.saves.load(Ordering::SeqCst);
        for _ in 0..12 {
            world.after(10).await;
        }
        assert_eq!(world.store.saves.load(Ordering::SeqCst), paused);
    }
}
