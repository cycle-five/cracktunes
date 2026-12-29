use super::{load, move_to, reclaim, save, Moved};
use crate::{
    music::{
        audit::Actor,
        guild_queue::{Place, Reservation},
        held::held_of,
        ops::{self, test_support::*, Filled},
        player::PlaySource,
        queue::{self, new_track, PutDown},
        shelf::{
            MemoryShelfStore, Shelf, ShelfStore, SlotGuard, Slots, StoredQueue, Whereabouts,
            QUEUE_LIMIT,
        },
        view::{QueueEntry, Requester, Standing},
        MusicData, PlaybackOwner,
    },
    saved_song::SavedSong,
};
use async_trait::async_trait;
use crack_common::{
    errors::CrackedError,
    messages::{SAVED_QUEUE_LABEL, SHELF_NOTHING_ACTIVE, SHELF_NOTHING_PARKED, SHELF_SLOT_BUSY},
};
use crack_types::QueryType;
use serenity::all::{GuildId, UserId};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

mod random;

const ANN: UserId = UserId::new(100);
const BOB: UserId = UserId::new(200);
const HERE: GuildId = GuildId::new(1);
const THERE: GuildId = GuildId::new(2);

/// A memory store that fails the save it is armed for.
#[derive(Default)]
struct Flaky {
    inner: MemoryShelfStore,
    /// Saves to let through before the one that fails.
    armed: Mutex<Option<usize>>,
    /// Holds the next save until it is let go.
    gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

/// A save held up: `entered` once it has begun, `release` to let it go.
struct Held {
    entered: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl Flaky {
    /// Fail the save after `through` more.
    fn arm(&self, through: usize) {
        *self.armed.lock().unwrap() = Some(through);
    }

    fn hold(&self) -> Held {
        let (entering, entered) = oneshot::channel();
        let (release, released) = oneshot::channel();
        *self.gate.lock().unwrap() = Some((entering, released));
        Held { entered, release }
    }

    fn disarm(&self) {
        *self.armed.lock().unwrap() = None;
    }
}

#[async_trait]
impl ShelfStore for Flaky {
    async fn load(&self, owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
        self.inner.load(owner).await
    }

    async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError> {
        let gate = self.gate.lock().unwrap().take();
        if let Some((entering, released)) = gate {
            entering.send(()).unwrap();
            released.await.unwrap();
        }
        {
            let mut armed = self.armed.lock().unwrap();
            match *armed {
                Some(0) => {
                    self.inner.fail_next_save();
                    *armed = None;
                },
                Some(through) => *armed = Some(through - 1),
                None => {},
            }
        }
        self.inner.save(shelf).await
    }
}

fn world(limit: usize) -> (MusicData, Arc<Flaky>) {
    let store = Arc::new(Flaky::default());
    let data = MusicData {
        slots: Slots::new(store.clone(), limit),
        ..test_music_data()
    };
    (data, store)
}

fn actor() -> Actor {
    Actor::web(UserId::new(9), "test")
}

fn link(name: &str) -> String {
    format!("https://example.invalid/{name}")
}

fn upload(name: &str) -> String {
    format!("https://cdn.discordapp.com/attachments/1/2/{name}.mp3")
}

async fn lease(data: &MusicData, guild: GuildId) -> crate::music::QueueGuard {
    data.lock_queue(guild, PlaybackOwner::Free, actor())
        .await
        .unwrap()
}

async fn add_at(data: &MusicData, guild: GuildId, who: UserId, name: &str, url: String) {
    let guard = lease(data, guild).await;
    let track = new_track(PlaySource::url(url), Some(titled(name)), Some(who));
    queue::enqueue_track_back(&guard, track).await;
}

async fn add(data: &MusicData, guild: GuildId, who: UserId, name: &str) {
    add_at(data, guild, who, name, link(name)).await;
}

fn entries(data: &MusicData, guild: GuildId) -> Vec<QueueEntry> {
    data.queues.get(guild).entries()
}

/// The titles in `guild`'s list; a loading place is `label…`.
fn titles(data: &MusicData, guild: GuildId) -> Vec<String> {
    entries(data, guild)
        .iter()
        .map(|e| e.title().unwrap_or("…").to_owned())
        .collect()
}

/// What of each entry a move may not change when it fails.
fn snapshot(data: &MusicData, guild: GuildId) -> Vec<(uuid::Uuid, Standing, Option<String>)> {
    entries(data, guild)
        .iter()
        .map(|e| (e.id, e.standing, e.title().map(str::to_owned)))
        .collect()
}

fn standings(data: &MusicData, guild: GuildId) -> Vec<Standing> {
    entries(data, guild).iter().map(|e| e.standing).collect()
}

fn parked(slot: &SlotGuard) -> Vec<String> {
    match &slot.slot().expect("a queue").at {
        Whereabouts::Parked(songs) => songs.iter().filter_map(|s| s.metadata().title).collect(),
        Whereabouts::Active(_) => panic!("active"),
    }
}

fn at(slot: &SlotGuard) -> Option<&Whereabouts> {
    slot.slot().map(|queue| &queue.at)
}

/// ANN's slot active in [`HERE`], with BOB's `b0` playing and `songs` of hers
/// waiting behind it.
async fn playing_here(songs: &[&str]) -> (MusicData, Arc<Flaky>, SlotGuard) {
    let (data, store) = world(QUEUE_LIMIT);
    add(&data, HERE, BOB, "b0").await;
    let mut slot = data.slots.open(ANN).await.unwrap();
    slot.start(None, HERE).unwrap();
    slot.commit().await.unwrap();
    for name in songs {
        add(&data, HERE, ANN, name).await;
    }
    (data, store, slot)
}

/// A place held for ANN in `guild` while `words` are looked up.
async fn hold_place(data: &MusicData, guild: GuildId, words: &str) -> Reservation {
    let guard = lease(data, guild).await;
    let held = held_of(&QueryType::Keywords(words.to_owned()));
    ops::reserve(&guard, Requester::User(ANN), held, Place::Back).await
}

/// The lookup for `place` answers.
async fn answer(data: &MusicData, place: Reservation) -> Filled {
    let track = new_track(
        PlaySource::url(link("found")),
        Some(titled("found")),
        Some(ANN),
    );
    ops::fill(data, actor(), place, track).await.unwrap()
}

fn loading_words(put: &PutDown) -> Vec<String> {
    put.loading
        .iter()
        .map(|(_, query)| match query {
            QueryType::Keywords(words) => words.clone(),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn save_parks_the_owners_waiting_songs() {
    let (data, store, mut slot) = playing_here(&["a1", "a2"]).await;
    add_at(&data, HERE, ANN, "up", upload("up")).await;
    let moved = save(&data, &mut slot, actor(), None).await.unwrap();
    assert_eq!(
        moved,
        Moved {
            songs: 2,
            stayed: 1
        }
    );
    assert_eq!(titles(&data, HERE), ["b0", "up"]);
    assert_eq!(parked(&slot), ["a1", "a2"]);
    assert_eq!(store.inner.stored(ANN)[0].songs.len(), 2);
    assert_eq!(
        save(&data, &mut slot, actor(), None)
            .await
            .unwrap_err()
            .error
            .to_string(),
        SHELF_NOTHING_ACTIVE
    );
}

#[tokio::test]
async fn save_with_an_image_leaves_the_songs_in_the_server() {
    for locked in [false, true] {
        let (data, _, mut slot) = playing_here(&["a1", "a2"]).await;
        let moved = save(&data, &mut slot, actor(), Some(locked)).await.unwrap();
        assert_eq!(
            moved,
            Moved {
                songs: 2,
                stayed: 0
            }
        );
        assert_eq!(titles(&data, HERE), ["b0", "a1", "a2"]);
        let image = Standing::Image { locked };
        assert_eq!(standings(&data, HERE), [Standing::Own, image, image]);
        assert_eq!(parked(&slot), ["a1", "a2"]);
    }
}

#[tokio::test]
async fn save_with_nothing_to_take_uses_the_queue_up() {
    for image in [None, Some(true)] {
        let (data, _, mut slot) = playing_here(&[]).await;
        add_at(&data, HERE, ANN, "up", upload("up")).await;
        add(&data, HERE, ANN, "paid").await;
        let paid = entries(&data, HERE)[2].id;
        data.queues.get(HERE).set_standing(paid, Standing::Bought);
        let moved = save(&data, &mut slot, actor(), image).await.unwrap();
        assert_eq!(
            moved,
            Moved {
                songs: 0,
                stayed: 1
            },
            "a paid one is not counted"
        );
        assert_eq!(slot.slot(), None);
        assert_eq!(titles(&data, HERE), ["b0", "up", "paid"]);
    }
}

#[tokio::test]
async fn a_save_that_cannot_commit_puts_the_songs_back() {
    let (data, store, mut slot) = playing_here(&["a1"]).await;
    let place = hold_place(&data, HERE, "slow").await;
    add(&data, HERE, BOB, "b1").await;

    store.arm(0);
    let failed = save(&data, &mut slot, actor(), None).await.unwrap_err();
    assert!(matches!(failed.error, CrackedError::SQLX(_)));
    // Back as one block at the end, the loading one with its query.
    assert_eq!(titles(&data, HERE), ["b0", "b1", "a1", "slow"]);
    assert_eq!(standings(&data, HERE), [Standing::Own; 4]);
    assert_eq!(loading_words(&failed.put_back), ["slow"]);
    assert_eq!(at(&slot), Some(&Whereabouts::Active(HERE)));
    assert!(data
        .queues
        .get(HERE)
        .is_pending(failed.put_back.loading[0].0.id()));
    assert!(!data.queues.get(HERE).is_pending(place.id()));

    // The guard forgot the move, so a later commit stores none of it.
    slot.commit().await.unwrap();
    assert_eq!(store.inner.stored(ANN)[0].guild_id, Some(HERE));
}

#[tokio::test]
async fn a_copy_that_cannot_commit_is_unmarked() {
    let (data, store, mut slot) = playing_here(&["a1", "a2"]).await;
    // One she already has an image of, loose.
    let first = entries(&data, HERE)[1].id;
    data.queues
        .get(HERE)
        .set_standing(first, Standing::Image { locked: false });
    let before = snapshot(&data, HERE);
    store.arm(0);
    let failed = save(&data, &mut slot, actor(), Some(true))
        .await
        .unwrap_err();
    assert!(failed.put_back.added.is_empty());
    assert_eq!(snapshot(&data, HERE), before);
    assert_eq!(at(&slot), Some(&Whereabouts::Active(HERE)));
}

/// What happens between a move's list change and its commit.
#[derive(Debug, Clone, Copy)]
enum Meanwhile {
    /// BOB's song is skipped.
    Skip,
    /// BOB's song finishes.
    Finish,
    Game,
}

const MEANWHILE: [Meanwhile; 3] = [Meanwhile::Skip, Meanwhile::Finish, Meanwhile::Game];

impl Meanwhile {
    async fn happen(self, data: &MusicData, guild: GuildId) {
        let playing = entries(data, guild)[0].id;
        match self {
            Self::Skip => {
                let guard = lease(data, guild).await;
                let _done = ops::skip_on(&guard, 1, None).await.unwrap();
            },
            Self::Finish => data
                .queues
                .fake_player(guild)
                .finish(playing, std::time::Duration::from_secs(1)),
            Self::Game => data.claim_playback(guild, PlaybackOwner::Game).unwrap(),
        }
        data.queues.get(guild).settled().await;
    }
}

/// Run a save or a load of ANN's, hold its commit, let `meanwhile` happen, then
/// fail the commit or let it through.
async fn held<F, T>(store: &Flaky, fail: bool, moving: F, meanwhile: impl std::future::Future) -> T
where
    F: std::future::Future<Output = T>,
{
    let gate = store.hold();
    if fail {
        store.arm(0);
    }
    let during = async {
        gate.entered.await.unwrap();
        meanwhile.await;
        gate.release.send(()).unwrap();
    };
    tokio::join!(moving, during).0
}

#[tokio::test]
async fn a_save_loses_nothing_to_what_happens_while_it_commits() {
    for meanwhile in MEANWHILE {
        for image in [None, Some(true)] {
            for fail in [false, true] {
                let (data, store, mut slot) = playing_here(&["a1", "a2"]).await;
                add(&data, HERE, BOB, "b1").await;
                let saving = save(&data, &mut slot, actor(), image);
                let during = meanwhile.happen(&data, HERE);
                let saved = held(&store, fail, saving, during).await;
                let case = format!("{meanwhile:?}, image {image:?}, fail {fail}");
                assert_eq!(saved.is_err(), fail, "{case}");

                let mut there = titles(&data, HERE);
                there.retain(|t| t.starts_with('a'));
                if fail || image.is_some() {
                    assert_eq!(there, ["a1", "a2"], "{case}");
                } else {
                    assert!(there.is_empty(), "{case}: {there:?}");
                }
                if fail {
                    assert_eq!(at(&slot), Some(&Whereabouts::Active(HERE)), "{case}");
                    let own = entries(&data, HERE)
                        .iter()
                        .all(|e| e.standing == Standing::Own);
                    assert!(own, "{case}");
                } else {
                    assert_eq!(parked(&slot), ["a1", "a2"], "{case}");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_load_loses_nothing_to_what_happens_while_it_commits() {
    for meanwhile in MEANWHILE {
        for fail in [false, true] {
            let (data, store, mut slot) = saved(Some(true)).await;
            add(&data, HERE, BOB, "b1").await;
            let image: Vec<_> = snapshot(&data, HERE)
                .into_iter()
                .filter(|(_, standing, _)| *standing != Standing::Own)
                .collect();
            let loading = load(&data, &mut slot, actor(), HERE);
            let during = meanwhile.happen(&data, HERE);
            let loaded = held(&store, fail, loading, during).await;
            let case = format!("{meanwhile:?}, fail {fail}");
            assert_eq!(loaded.is_err(), fail, "{case}");

            let mut now = snapshot(&data, HERE);
            now.retain(|(_, _, t)| t.as_ref().is_some_and(|t| t.starts_with('a')));
            if fail {
                assert_eq!(now, image, "{case}");
                assert_eq!(parked(&slot), ["a1", "a2"], "{case}");
            } else {
                // The image has gone, but for a song of it that had started.
                let own: Vec<_> = now.iter().filter(|e| e.1 == Standing::Own).collect();
                assert_eq!(own.len(), 2, "{case}");
                let started = entries(&data, HERE)[0].standing != Standing::Own;
                assert_eq!(now.len(), 2 + usize::from(started), "{case}");
                assert_eq!(at(&slot), Some(&Whereabouts::Active(HERE)), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_lifted_place_answered_while_a_save_commits_is_asked_for_again() {
    for fail in [false, true] {
        let (data, store, mut slot) = playing_here(&[]).await;
        let place = hold_place(&data, HERE, "slow").await;
        let saving = save(&data, &mut slot, actor(), None);
        let answer = answer(&data, place);
        let saved = held(&store, fail, saving, async {
            assert!(matches!(answer.await, Filled::Gone));
        })
        .await;
        match saved {
            Ok(_) => assert_eq!(parked(&slot), ["slow"]),
            Err(failed) => assert_eq!(loading_words(&failed.put_back), ["slow"]),
        }
    }
}

#[tokio::test]
async fn an_image_place_answered_while_a_load_commits_is_not_stranded() {
    for found in [false, true] {
        let (data, store, mut slot) = playing_here(&[]).await;
        let place = hold_place(&data, HERE, "slow").await;
        save(&data, &mut slot, actor(), Some(true)).await.unwrap();
        let id = place.id();
        let loading = load(&data, &mut slot, actor(), HERE);
        let lookup = async {
            if found {
                assert!(matches!(answer(&data, place).await, Filled::Queued(_)));
            } else {
                ops::fail(place).await;
            }
        };
        assert!(held(&store, true, loading, lookup).await.is_err());

        let left = entries(&data, HERE);
        if found {
            let image = Standing::Image { locked: true };
            assert_eq!(standings(&data, HERE), [Standing::Own, image]);
            assert_eq!((left[1].id, left[1].pending), (id, false));
        } else {
            assert_eq!(titles(&data, HERE), ["b0"]);
        }
    }
}

#[tokio::test]
async fn a_failed_load_keeps_the_queue_when_the_bot_has_left() {
    let (data, store, mut slot) = saved(None).await;
    let loading = load(&data, &mut slot, actor(), THERE);
    let leaving = async { data.queues.discard(THERE) };
    assert!(held(&store, true, loading, leaving).await.is_err());
    assert_eq!(parked(&slot), ["a1", "a2"]);
}

#[tokio::test]
async fn a_block_of_loaded_songs_is_called_what_its_queue_is() {
    for name in [None, Some("road trip")] {
        let (data, _, mut slot) = saved(None).await;
        let id = slot.slot().unwrap().id;
        assert!(slot.rename(id, name.map(str::to_owned)));
        load(&data, &mut slot, actor(), THERE).await.unwrap();
        let labels: Vec<String> = data
            .queues
            .get(THERE)
            .blocks()
            .into_iter()
            .map(|b| b.label)
            .collect();
        assert_eq!(labels, [name.unwrap_or(SAVED_QUEUE_LABEL)]);
    }
}

#[tokio::test]
async fn a_move_says_how_many_stayed_and_whether_it_parked() {
    // Moved, used up by the save, and each half failing.
    let (data, _, mut slot) = playing_here(&["a1"]).await;
    add_at(&data, HERE, ANN, "up", upload("up")).await;
    let moved = move_to(&data, &mut slot, actor(), THERE, None)
        .await
        .unwrap();
    assert_eq!((moved.put.added.len(), moved.stayed), (1, 1));

    let (data, _, mut slot) = playing_here(&[]).await;
    add_at(&data, HERE, ANN, "up", upload("up")).await;
    let moved = move_to(&data, &mut slot, actor(), THERE, None)
        .await
        .unwrap();
    assert_eq!((moved.put.added.len(), moved.stayed), (0, 1));

    for (through, parked) in [(0, false), (1, true)] {
        let (data, store, mut slot) = playing_here(&["a1"]).await;
        add_at(&data, HERE, ANN, "up", upload("up")).await;
        store.arm(through);
        let failed = move_to(&data, &mut slot, actor(), THERE, None)
            .await
            .unwrap_err();
        assert_eq!((failed.stayed, failed.parked), (1, parked), "{through}");
    }
}

/// ANN's songs `a1` and `a2` parked, saved from [`HERE`].
async fn saved(image: Option<bool>) -> (MusicData, Arc<Flaky>, SlotGuard) {
    let (data, store, mut slot) = playing_here(&["a1", "a2"]).await;
    save(&data, &mut slot, actor(), image).await.unwrap();
    (data, store, slot)
}

#[tokio::test]
async fn load_puts_the_songs_down_and_the_queue_is_active_there() {
    let (data, store, mut slot) = saved(None).await;
    add(&data, THERE, BOB, "c0").await;
    let put = load(&data, &mut slot, actor(), THERE).await.unwrap();
    assert_eq!((put.ready, put.loading.len()), (2, 0));
    assert_eq!(titles(&data, THERE), ["c0", "a1", "a2"]);
    assert_eq!(at(&slot), Some(&Whereabouts::Active(THERE)));
    assert_eq!(store.inner.stored(ANN)[0].guild_id, Some(THERE));
    let again = load(&data, &mut slot, actor(), HERE).await.unwrap_err();
    assert_eq!(again.to_string(), SHELF_SLOT_BUSY);
}

#[tokio::test]
async fn load_ends_the_owners_image_there() {
    let (data, _, mut slot) = saved(Some(true)).await;
    let put = load(&data, &mut slot, actor(), HERE).await.unwrap();
    assert_eq!(put.ready, 2);
    assert_eq!(titles(&data, HERE), ["b0", "a1", "a2"]);
    assert_eq!(standings(&data, HERE), [Standing::Own; 3]);
}

#[tokio::test]
async fn a_load_that_cannot_commit_changes_nothing() {
    let (data, store, mut slot) = saved(Some(true)).await;
    let before = snapshot(&data, HERE);
    store.arm(0);
    assert!(load(&data, &mut slot, actor(), HERE).await.is_err());
    assert_eq!(snapshot(&data, HERE), before);
    assert_eq!(parked(&slot), ["a1", "a2"]);

    // In a silent room the first song had started; it goes too.
    store.arm(0);
    assert!(load(&data, &mut slot, actor(), THERE).await.is_err());
    data.queues.get(THERE).settled().await;
    assert!(entries(&data, THERE).is_empty());
}

#[tokio::test]
async fn load_with_nothing_parked_changes_nothing() {
    let (data, _) = world(QUEUE_LIMIT);
    let mut slot = data.slots.open(ANN).await.unwrap();
    let refused = load(&data, &mut slot, actor(), HERE).await.unwrap_err();
    assert_eq!(refused.to_string(), SHELF_NOTHING_PARKED);
}

#[tokio::test]
async fn move_to_saves_and_loads() {
    let (data, _, mut slot) = playing_here(&["a1", "a2"]).await;
    let put = move_to(&data, &mut slot, actor(), THERE, Some(false))
        .await
        .unwrap();
    assert_eq!(put.put.ready, 2);
    assert_eq!(titles(&data, THERE), ["a1", "a2"]);
    assert_eq!(titles(&data, HERE), ["b0", "a1", "a2"]);
    assert_eq!(at(&slot), Some(&Whereabouts::Active(THERE)));
    // Where it already is, nothing moves.
    let put = move_to(&data, &mut slot, actor(), THERE, None)
        .await
        .unwrap();
    assert!(put.put.added.is_empty());
    assert_eq!(titles(&data, THERE), ["a1", "a2"]);
}

#[tokio::test]
async fn move_to_does_not_load_the_next_queue_when_this_one_is_used_up() {
    let (data, _) = world(QUEUE_LIMIT);
    let mut slot = data.slots.open(ANN).await.unwrap();
    slot.start(None, HERE).unwrap();
    let next = slot.create(None).unwrap().id;
    slot.add(
        next,
        vec![SavedSong {
            title: Some("later".into()),
            ..SavedSong::default()
        }],
    )
    .unwrap();
    slot.commit().await.unwrap();
    let put = move_to(&data, &mut slot, actor(), THERE, None)
        .await
        .unwrap();
    assert!(put.put.added.is_empty());
    assert_eq!(parked(&slot), ["later"]);
}

#[tokio::test]
async fn a_move_whose_load_cannot_commit_leaves_the_queue_parked() {
    let (data, store, mut slot) = playing_here(&["a1"]).await;
    store.arm(1);
    let failed = move_to(&data, &mut slot, actor(), THERE, None)
        .await
        .unwrap_err();
    assert!(failed.put_back.added.is_empty());
    assert_eq!(parked(&slot), ["a1"]);
    assert_eq!(titles(&data, HERE), ["b0"]);
    assert!(entries(&data, THERE).is_empty());
}

#[tokio::test]
async fn a_game_refuses_every_move_and_nothing_changes() {
    let (data, _, mut slot) = playing_here(&["a1"]).await;
    let game = |guild| data.claim_playback(guild, PlaybackOwner::Game).unwrap();
    let refused = |e: &CrackedError| matches!(e, CrackedError::GameInProgress);
    let before = snapshot(&data, HERE);

    // A game where it is going.
    game(THERE);
    let failed = move_to(&data, &mut slot, actor(), THERE, None)
        .await
        .unwrap_err();
    assert!(refused(&failed.error));
    data.release_playback(THERE);

    // A game where it is.
    game(HERE);
    let failed = save(&data, &mut slot, actor(), None).await.unwrap_err();
    assert!(refused(&failed.error));
    let failed = move_to(&data, &mut slot, actor(), THERE, None)
        .await
        .unwrap_err();
    assert!(refused(&failed.error));
    let failed = reclaim(&data, ANN, actor(), HERE).await.unwrap_err();
    assert!(refused(&failed));
    assert_eq!(snapshot(&data, HERE), before);
    assert_eq!(at(&slot), Some(&Whereabouts::Active(HERE)));
    data.release_playback(HERE);

    save(&data, &mut slot, actor(), None).await.unwrap();
    game(HERE);
    let failed = load(&data, &mut slot, actor(), HERE).await.unwrap_err();
    assert!(refused(&failed));
    assert_eq!(parked(&slot), ["a1"]);
}

#[tokio::test]
async fn reclaim_ends_the_owners_image() {
    let (data, _, slot) = saved(Some(true)).await;
    drop(slot);
    assert_eq!(reclaim(&data, BOB, actor(), HERE).await.unwrap(), 0);
    assert_eq!(reclaim(&data, ANN, actor(), HERE).await.unwrap(), 2);
    assert_eq!(titles(&data, HERE), ["b0"]);
}

#[tokio::test]
async fn two_moves_of_one_person_take_turns() {
    let (data, _, slot) = playing_here(&["a1", "a2"]).await;
    drop(slot);
    // Something plays in each, so that none of hers starts and stays behind.
    add(&data, THERE, BOB, "c0").await;
    add(&data, GuildId::new(3), BOB, "d0").await;
    let to = |guild| {
        let data = data.clone();
        tokio::spawn(async move {
            let mut slot = data.slots.open(ANN).await.unwrap();
            move_to(&data, &mut slot, actor(), guild, None)
                .await
                .map(|moved| moved.put.added.len())
                .unwrap()
        })
    };
    let (first, second) = tokio::join!(to(THERE), to(GuildId::new(3)));
    assert_eq!((first.unwrap(), second.unwrap()), (2, 2));
    let slot = data.slots.open(ANN).await.unwrap();
    let Some(Whereabouts::Active(last)) = at(&slot) else {
        panic!("not active");
    };
    let all: usize = [HERE, THERE, GuildId::new(3)]
        .into_iter()
        .map(|g| {
            titles(&data, g)
                .iter()
                .filter(|t| t.starts_with('a'))
                .count()
        })
        .sum();
    assert_eq!((all, titles(&data, *last).len()), (2, 3));
}
