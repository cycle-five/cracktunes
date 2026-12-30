//! One person's queues: the [`Shelf`] they are on, where it is stored, and the
//! one-at-a-time access to it.
//!
//! The front of the shelf is the slot, the only queue that can be active.
//!
//! Memory is the truth: a shelf is loaded from the store once in a process and
//! the store gets copies from then on. A change is made to a copy
//! ([`SlotGuard`]) and kept in memory, numbered; the write that follows holds
//! no shelf. A write that fails, or takes longer than [`STORE_LIMIT`], undoes
//! nothing: the shelf stays unsaved until a later write or [`Slots::flush`]
//! takes it, and is lost if the process ends first. A first read that failed is
//! not waited for again for [`LOAD_AGAIN_AFTER`].
//!
//! # Lock order
//!
//! A person's shelf, then one guild's queue ([`crate::music::MusicData::lock_queue`]).
//! Never two guilds' at once. Neither is held across a lookup. Only a restart
//! holds several shelves at once ([`crate::music::homecoming`]).
//!
//! A person's write lock keeps their writes one at a time and comes last: who
//! holds it waits for the store and for nothing else, never a shelf or a lease.
//! So a shelf's holder may wait for it ([`SlotGuard::commit`]).

use crate::saved_song::SavedSong;
use async_trait::async_trait;
use crack_common::{
    errors::CrackedError,
    messages::{
        SHELF_NOTHING_ACTIVE, SHELF_NOTHING_PARKED, SHELF_NOT_PARKED, SHELF_NO_ROOM,
        SHELF_NO_SUCH_QUEUE, SHELF_READ_SLOW, SHELF_SLOT_BUSY,
    },
};
use dashmap::DashMap;
use futures::StreamExt;
use serenity::all::{GuildId, UserId};
use std::{
    collections::VecDeque,
    ops::{Deref, DerefMut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, PoisonError,
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    time::Instant,
};
use uuid::Uuid;

/// How many queues a person has.
pub const QUEUE_LIMIT: usize = 2;

/// How long a write, or the first read, may take before it counts as failed.
/// The first read holds the person's shelf; a write holds their write lock.
const STORE_LIMIT: Duration = Duration::from_secs(5);

/// How long after a first read failed that person's shelf is not read again.
const LOAD_AGAIN_AFTER: Duration = Duration::from_secs(30);

/// How many shelves [`Slots::flush`] writes at once.
const FLUSH_AT_ONCE: usize = 8;

/// How far the place in a playing song moves before the songs last known are
/// replaced for that alone: it changes all the time.
const PLACE_NOTED_EVERY: Duration = Duration::from_secs(30);

/// Whether `now` says something that `before` does not, apart from a place in
/// a song having moved a little.
fn news(before: &[SavedSong], now: &[SavedSong]) -> bool {
    let at = |song: &SavedSong| song.at.unwrap_or_default();
    let other = |(a, b): (&SavedSong, &SavedSong)| {
        let placed_as_b = SavedSong {
            at: b.at,
            ..a.clone()
        };
        placed_as_b != *b || at(a).abs_diff(at(b)) >= PLACE_NOTED_EVERY
    };
    before.len() != now.len() || before.iter().zip(now).any(other)
}

/// Where a queue's songs are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Whereabouts {
    /// In that server's list, which holds the songs. If the bot leaves, they
    /// are parked from the list it left
    /// ([`Queues::discard`](crate::music::guild_queue::Queues::discard)).
    Active {
        guild: GuildId,
        /// The songs as last known on the shelf, stored so that a new process
        /// has something to park. 🔑 Out of date as soon as the list changes:
        /// nothing in this process may read songs from it, except to store
        /// them. [`Shelf::seen`] replaces them.
        last: Vec<SavedSong>,
    },
    /// On the shelf.
    Parked {
        /// Next to play first.
        songs: Vec<SavedSong>,
        /// The server it was active in when the last process ended, so that
        /// it can go back there ([`Shelf::reactivate`]). Any change to the
        /// queue clears it. Another queue going in front is not one, but
        /// [`Shelf::switch`] clears it on every queue.
        was_in: Option<GuildId>,
        /// The server and entry of a song of the queue's that was left playing
        /// there to finish, and can still be fetched ([`Shelf::fetched`]).
        /// Never stored. Only the slot's queue has one; it may have no other
        /// song.
        finishing: Option<(GuildId, Uuid)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonQueue {
    pub id: Uuid,
    pub name: Option<String>,
    pub at: Whereabouts,
}

impl PersonQueue {
    /// How many songs it has, as last known when it is active.
    #[must_use]
    #[expect(
        clippy::len_without_is_empty,
        reason = "a count to tell, not a container"
    )]
    pub fn len(&self) -> usize {
        match &self.at {
            Whereabouts::Active { last, .. } => last.len(),
            Whereabouts::Parked { songs, .. } => songs.len(),
        }
    }

    fn forget_where_it_was(&mut self) {
        if let Whereabouts::Parked { was_in, .. } = &mut self.at {
            *was_in = None;
        }
    }
}

/// A queue as a store keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredQueue {
    pub id: Uuid,
    pub name: Option<String>,
    pub songs: Vec<SavedSong>,
    /// The server it was active in.
    pub guild_id: Option<GuildId>,
}

/// What [`Shelf::create`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub id: Uuid,
    /// The queues over the limit, no longer on the shelf.
    pub fell_off: Vec<PersonQueue>,
}

/// [`Shelf::switch`] changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchRefused {
    /// The queue in the slot is active.
    SlotBusy,
    /// No queue has that id.
    Unknown,
}

/// No parked queue has that id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotParked;

/// [`Shelf::park`]: the slot holds no active queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NothingActive;

/// [`Shelf::take`]: the slot holds no parked songs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NothingParked;

/// The queue in the slot is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotBusy;

/// [`Shelf::create`]: the limit is one queue, and it is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoRoom;

/// Makes each refusal an error that says `words` to the person refused.
macro_rules! refusal {
    ($($refused:ident($me:ident) => $words:expr;)*) => {$(
        impl std::fmt::Display for $refused {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.words())
            }
        }

        impl std::error::Error for $refused {}

        impl $refused {
            fn words(self) -> &'static str {
                let $me = self;
                $words
            }
        }

        impl From<$refused> for CrackedError {
            fn from(refused: $refused) -> Self {
                Self::Other(refused.words())
            }
        }
    )*};
}

refusal! {
    SwitchRefused(refused) => match refused {
        SwitchRefused::SlotBusy => SHELF_SLOT_BUSY,
        SwitchRefused::Unknown => SHELF_NO_SUCH_QUEUE,
    };
    NotParked(_refused) => SHELF_NOT_PARKED;
    NothingActive(_refused) => SHELF_NOTHING_ACTIVE;
    NothingParked(_refused) => SHELF_NOTHING_PARKED;
    NoRoom(_refused) => SHELF_NO_ROOM;
    SlotBusy(_refused) => SHELF_SLOT_BUSY;
}

/// One person's queues. The front is the slot; the others are parked, newest
/// first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shelf {
    owner: UserId,
    queues: VecDeque<PersonQueue>,
    limit: usize,
    /// See [`Shelf::came_back`].
    came_back: Option<Uuid>,
}

impl Shelf {
    /// An empty shelf of at most `limit` queues, and never less than one.
    #[must_use]
    pub fn new(owner: UserId, limit: usize) -> Self {
        Self {
            owner,
            queues: VecDeque::new(),
            limit: limit.max(1),
            came_back: None,
        }
    }

    /// The shelf as a new process finds it, every queue parked. A queue that
    /// was stored active is parked with the songs last known of it, and left
    /// out when there are none. One that stays remembers that server.
    /// More queues than `limit` stay until the next [`Self::trim`].
    #[must_use]
    pub fn from_stored(owner: UserId, limit: usize, stored: Vec<StoredQueue>) -> Self {
        let mut shelf = Self::new(owner, limit);
        shelf.queues = stored
            .into_iter()
            .filter(|q| q.guild_id.is_none() || !q.songs.is_empty())
            .map(|q| PersonQueue {
                id: q.id,
                name: q.name,
                at: Whereabouts::Parked {
                    songs: q.songs,
                    was_in: q.guild_id,
                    finishing: None,
                },
            })
            .collect();
        shelf
    }

    /// The queues as a store keeps them, the slot first.
    #[must_use]
    pub fn stored(&self) -> Vec<StoredQueue> {
        self.queues
            .iter()
            .map(|q| {
                let (songs, guild_id) = match &q.at {
                    Whereabouts::Active { guild, last } => (last.clone(), Some(*guild)),
                    // With nothing but a song that is finishing, it is
                    // stored as an active queue with nothing left is, which a
                    // new process leaves out.
                    Whereabouts::Parked {
                        songs, finishing, ..
                    } => {
                        let server = finishing.filter(|_| songs.is_empty()).map(|f| f.0);
                        (songs.clone(), server)
                    },
                };
                StoredQueue {
                    id: q.id,
                    name: q.name.clone(),
                    songs,
                    guild_id,
                }
            })
            .collect()
    }

    #[must_use]
    pub fn owner(&self) -> UserId {
        self.owner
    }

    #[must_use]
    pub fn slot(&self) -> Option<&PersonQueue> {
        self.queues.front()
    }

    /// The queue [`Self::reactivate`] put back where it was, or
    /// [`Self::restart`] started, until it is next parked: its owner counts as
    /// having been there. Not stored.
    #[must_use]
    pub fn came_back(&self) -> Option<Uuid> {
        self.came_back
    }

    /// Every queue, the slot first.
    pub fn queues(&self) -> impl Iterator<Item = &PersonQueue> {
        self.queues.iter()
    }

    /// Start an empty queue in front, or second when the slot is active. Over
    /// the limit, the queue at the end falls off: one, never more, so a shelf
    /// that was over it stays so until [`Self::trim`].
    ///
    /// # Errors
    ///
    /// [`NoRoom`] when the limit is one and that queue is active.
    pub fn create(&mut self, name: Option<String>) -> Result<Created, NoRoom> {
        if self.limit == 1 && self.slot_active() {
            return Err(NoRoom);
        }
        self.forget_finishing();
        let id = Uuid::new_v4();
        let queue = PersonQueue {
            id,
            name,
            at: Whereabouts::Parked {
                songs: Vec::new(),
                was_in: None,
                finishing: None,
            },
        };
        self.queues.insert(usize::from(self.slot_active()), queue);
        // Only the front can be active, and the limit is at least one, so
        // what falls off is parked.
        let over = self.queues.len() > self.limit;
        let last = if over { self.queues.pop_back() } else { None };
        Ok(Created {
            id,
            fell_off: last.into_iter().collect(),
        })
    }

    /// Start a queue in front that is active in `guild` at once, for songs
    /// that go straight into the server's list; returns its id. A parked queue
    /// in the slot moves back, unless it has no songs: then it is the one that
    /// starts, and `name` is not used.
    ///
    /// Nothing is dropped, so the shelf may be over its limit until
    /// [`Self::trim`].
    ///
    /// # Errors
    ///
    /// [`SlotBusy`] when the slot is active.
    pub fn start(&mut self, name: Option<String>, guild: GuildId) -> Result<Uuid, SlotBusy> {
        if self.slot_active() {
            return Err(SlotBusy);
        }
        let at = Whereabouts::Active {
            guild,
            last: Vec::new(),
        };
        match self.queues.front_mut() {
            Some(front) if matches!(&front.at, Whereabouts::Parked { songs, .. } if songs.is_empty()) =>
            {
                front.at = at;
                Ok(front.id)
            },
            _ => {
                self.forget_finishing();
                let id = Uuid::new_v4();
                self.queues.push_front(PersonQueue { id, name, at });
                Ok(id)
            },
        }
    }

    /// [`Self::start`] for songs a restart puts back that are no queue's on
    /// this shelf. It counts as [`Self::came_back`].
    ///
    /// # Errors
    ///
    /// [`SlotBusy`] when the slot is active.
    pub fn restart(&mut self, guild: GuildId) -> Result<Uuid, SlotBusy> {
        let id = self.start(None, guild)?;
        self.came_back = Some(id);
        Ok(id)
    }

    /// Cut the shelf to its limit; returns the queues that fell off the end.
    /// The limit is at least one, so the slot stays.
    pub(crate) fn trim(&mut self) -> Vec<PersonQueue> {
        let over = self.limit.min(self.queues.len());
        self.queues.split_off(over).into()
    }

    /// The active queue's last song has gone: the queue is gone, and the next
    /// one takes the slot, parked.
    ///
    /// # Errors
    ///
    /// [`NothingActive`] when the slot is not active.
    pub fn used_up(&mut self) -> Result<(), NothingActive> {
        self.park(Vec::new())
    }

    /// `false`: there is no such queue.
    pub fn rename(&mut self, id: Uuid, name: Option<String>) -> bool {
        let Some(queue) = self.queues.iter_mut().find(|q| q.id == id) else {
            return false;
        };
        queue.name = name;
        queue.forget_where_it_was();
        true
    }

    /// Take a queue off the shelf, active or not.
    pub fn destroy(&mut self, id: Uuid) -> Option<PersonQueue> {
        let at = self.position(id)?;
        self.queues.remove(at)
    }

    /// Bring a queue to the slot.
    ///
    /// # Errors
    ///
    /// [`SwitchRefused::SlotBusy`] when the slot is active, whatever the id,
    /// and [`SwitchRefused::Unknown`] when no queue has it.
    pub fn switch(&mut self, id: Uuid) -> Result<(), SwitchRefused> {
        if self.slot_active() {
            return Err(SwitchRefused::SlotBusy);
        }
        let queue = self.destroy(id).ok_or(SwitchRefused::Unknown)?;
        if self.queues.front().is_some_and(|front| front.id != id) {
            self.forget_finishing();
        }
        self.queues.push_front(queue);
        self.queues
            .iter_mut()
            .for_each(PersonQueue::forget_where_it_was);
        Ok(())
    }

    /// Add songs to the end of a parked queue.
    ///
    /// # Errors
    ///
    /// [`NotParked`] when the queue is active or not there.
    pub fn add(&mut self, id: Uuid, songs: Vec<SavedSong>) -> Result<(), NotParked> {
        let (kept, was_in) = self.parked_mut(id)?;
        kept.extend(songs);
        *was_in = None;
        Ok(())
    }

    /// Remove the song at `at` of a parked queue, if it is still `song`.
    ///
    /// # Errors
    ///
    /// [`NotParked`] when the queue is active or not there.
    pub fn remove(&mut self, id: Uuid, at: usize, song: &SavedSong) -> Result<bool, NotParked> {
        let (songs, was_in) = self.parked_mut(id)?;
        let found = songs.get(at) == Some(song);
        if found {
            songs.remove(at);
            *was_in = None;
        }
        Ok(found)
    }

    /// Park the active queue with the songs it had left. With none left it is
    /// gone, and the next queue takes the slot.
    ///
    /// # Errors
    ///
    /// [`NothingActive`] when the slot is not active.
    pub fn park(&mut self, songs: Vec<SavedSong>) -> Result<(), NothingActive> {
        self.park_as(songs, None)
    }

    /// [`Self::park`], one song of the queue's left playing to finish: the
    /// entry `finishing.1` in the server `finishing.0`. The queue stays while
    /// it does, whatever else it has.
    ///
    /// # Errors
    ///
    /// [`NothingActive`] when the slot is not active.
    pub fn park_finishing(
        &mut self,
        songs: Vec<SavedSong>,
        finishing: (GuildId, Uuid),
    ) -> Result<(), NothingActive> {
        self.park_as(songs, Some(finishing))
    }

    fn park_as(
        &mut self,
        songs: Vec<SavedSong>,
        finishing: Option<(GuildId, Uuid)>,
    ) -> Result<(), NothingActive> {
        let Some(slot) = self.queues.front_mut() else {
            return Err(NothingActive);
        };
        if !matches!(slot.at, Whereabouts::Active { .. }) {
            return Err(NothingActive);
        }
        if songs.is_empty() && finishing.is_none() {
            self.queues.pop_front();
        } else {
            slot.at = Whereabouts::Parked {
                songs,
                was_in: None,
                finishing,
            };
        }
        self.came_back = None;
        Ok(())
    }

    /// The server and entry of the song the queue in the slot is finishing.
    #[must_use]
    pub fn finishing(&self) -> Option<(GuildId, Uuid)> {
        match self.slot()?.at {
            Whereabouts::Parked { finishing, .. } => finishing,
            Whereabouts::Active { .. } => None,
        }
    }

    /// The song that was finishing is `song` of the queue, next to play; with
    /// `None` it is no more the queue's. A queue left with nothing is used up.
    pub fn fetched(&mut self, song: Option<SavedSong>) {
        let Some(slot) = self.queues.front_mut() else {
            return;
        };
        let Whereabouts::Parked {
            songs,
            was_in,
            finishing,
        } = &mut slot.at
        else {
            return;
        };
        if finishing.take().is_none() {
            return;
        }
        if let Some(song) = song {
            songs.insert(0, song);
            *was_in = None;
        }
        if songs.is_empty() {
            self.queues.pop_front();
        }
    }

    /// The song finishing, if any, plays out and is not fetched.
    pub fn forget_finishing(&mut self) {
        self.fetched(None);
    }

    /// Take the songs of the parked queue in the slot; it is active in `guild`.
    /// A queue finishing a song there may have no other.
    ///
    /// # Errors
    ///
    /// [`NothingParked`] when the slot is active, empty or has no songs.
    pub fn take(&mut self, guild: GuildId) -> Result<Vec<SavedSong>, NothingParked> {
        let slot = self.queues.front_mut().ok_or(NothingParked)?;
        let songs = match &mut slot.at {
            Whereabouts::Parked {
                songs, finishing, ..
            } if !songs.is_empty() || finishing.is_some_and(|(there, _)| there == guild) => {
                std::mem::take(songs)
            },
            _ => return Err(NothingParked),
        };
        slot.at = Whereabouts::Active {
            guild,
            last: songs.clone(),
        };
        Ok(songs)
    }

    /// Replace the songs last known of the active queue with `songs`. `true`:
    /// they changed, a place by [`PLACE_NOTED_EVERY`] or more. `false` too when
    /// no queue is active.
    pub fn seen(&mut self, songs: Vec<SavedSong>) -> bool {
        match self.queues.front_mut() {
            Some(PersonQueue {
                at: Whereabouts::Active { last, .. },
                ..
            }) if news(last, &songs) => {
                *last = songs;
                true
            },
            _ => false,
        }
    }

    /// [`Self::seen`], a place having moved at all counting.
    pub(crate) fn seen_exactly(&mut self, songs: Vec<SavedSong>) -> bool {
        match self.queues.front_mut() {
            Some(PersonQueue {
                at: Whereabouts::Active { last, .. },
                ..
            }) if *last != songs => {
                *last = songs;
                true
            },
            _ => false,
        }
    }

    /// Bring the queue `id` to the slot, active in `guild` again, if it was
    /// there when the last process ended and nothing has changed it since.
    /// `false`: nothing changed, for that reason or because a queue is active.
    pub fn reactivate(&mut self, id: Uuid, guild: GuildId) -> bool {
        if self.slot_active() {
            return false;
        }
        let was_there = |q: &PersonQueue| {
            q.id == id && matches!(q.at, Whereabouts::Parked { was_in: Some(g), .. } if g == guild)
        };
        let Some(at) = self.queues.iter().position(was_there) else {
            return false;
        };
        let Some(mut queue) = self.queues.remove(at) else {
            return false;
        };
        if let Whereabouts::Parked { songs, .. } = &mut queue.at {
            let last = std::mem::take(songs);
            queue.at = Whereabouts::Active { guild, last };
        }
        self.queues.push_front(queue);
        self.came_back = Some(id);
        true
    }

    fn slot_active(&self) -> bool {
        matches!(
            self.slot(),
            Some(PersonQueue {
                at: Whereabouts::Active { .. },
                ..
            })
        )
    }

    fn position(&self, id: Uuid) -> Option<usize> {
        self.queues.iter().position(|q| q.id == id)
    }

    /// The songs of the parked queue `id`, and the server it was in.
    fn parked_mut(
        &mut self,
        id: Uuid,
    ) -> Result<(&mut Vec<SavedSong>, &mut Option<GuildId>), NotParked> {
        match self.queues.iter_mut().find(|q| q.id == id) {
            Some(PersonQueue {
                at: Whereabouts::Parked { songs, was_in, .. },
                ..
            }) => Ok((songs, was_in)),
            _ => Err(NotParked),
        }
    }
}

/// Where shelves are kept.
///
/// One process is assumed: two that change the same shelf are not kept apart,
/// and the later save wins.
#[async_trait]
pub trait ShelfStore: Send + Sync {
    /// The owner's queues, the slot first.
    async fn load(&self, owner: UserId) -> Result<Vec<StoredQueue>, CrackedError>;
    /// Replace all of the owner's queues with those of `shelf`.
    async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError>;
}

/// One person's entry in [`Slots`].
#[derive(Default)]
struct Person {
    /// The shelf as last kept; `None` until it is first loaded.
    shelf: Arc<Mutex<Option<Shelf>>>,
    /// What is to be stored. Never held across a wait.
    latest: std::sync::Mutex<Latest>,
    /// Held by the one who is writing.
    writing: Mutex<()>,
    /// Whether a write is already waiting its turn.
    queued: AtomicBool,
    /// When the first read last failed.
    failed: std::sync::Mutex<Option<Instant>>,
    /// Where the kept shelf is active, readable while `shelf` is held.
    at: std::sync::Mutex<InSlot>,
}

/// The shelf as last kept, for a writer to take without holding it.
#[derive(Default)]
struct Latest {
    shelf: Option<Shelf>,
    /// How many times one was kept.
    revision: u64,
    /// The revision the store has.
    stored: u64,
}

fn locked<T>(lock: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Person {
    /// Note where `shelf`, which is being kept, is active.
    fn note(&self, shelf: &Shelf) {
        let active = shelf.slot().and_then(|queue| match queue.at {
            Whereabouts::Active { guild, .. } => Some((guild, queue.id)),
            Whereabouts::Parked { .. } => None,
        });
        *locked(&self.at) = InSlot::Read(active);
    }

    /// Whether a shelf was kept that the store does not have.
    fn unsaved(&self) -> bool {
        let latest = locked(&self.latest);
        latest.revision != latest.stored
    }

    /// The newest kept shelf and its revision, if the store does not have it.
    fn unstored(&self) -> Option<(Shelf, u64)> {
        let latest = locked(&self.latest);
        let shelf = latest.shelf.as_ref()?;
        (latest.revision != latest.stored).then(|| (shelf.clone(), latest.revision))
    }

    fn failed_lately(&self) -> bool {
        locked(&self.failed).is_some_and(|at| at.elapsed() < LOAD_AGAIN_AFTER)
    }
}

/// What the shelf in memory holds in its slot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum InSlot {
    /// The shelf is not in memory: never read, or its first read is under way.
    #[default]
    Unread,
    /// The server and id of the active queue, if there is one.
    Read(Option<(GuildId, Uuid)>),
}

/// Write what `person` keeps, if the store does not have it. One at a time, and
/// each takes what is newest once it is its turn, so that an older shelf never
/// lands on a newer one. `false`: the store would not.
async fn write(store: &dyn ShelfStore, person: &Person) -> bool {
    let _turn = person.writing.lock().await;
    write_newest(store, person).await
}

/// [`write`] for who holds the person's write lock.
async fn write_newest(store: &dyn ShelfStore, person: &Person) -> bool {
    let Some((shelf, revision)) = person.unstored() else {
        return true;
    };
    let error = match tokio::time::timeout(STORE_LIMIT, store.save(&shelf)).await {
        Ok(Ok(())) => {
            // A newer revision stays unsaved.
            locked(&person.latest).stored = revision;
            return true;
        },
        Ok(Err(error)) => error.to_string(),
        Err(late) => late.to_string(),
    };
    tracing::warn!(user = %shelf.owner, %error, "a shelf is not stored; memory keeps it");
    false
}

/// Somebody holds the shelf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Held;

/// Everybody's shelves, one holder per person. Clones share the store, the
/// shelves and the locks. The default has no store.
///
/// A person's entry stays for the life of the process.
#[derive(Clone, Default)]
pub struct Slots {
    store: Option<Arc<dyn ShelfStore>>,
    limit: usize,
    people: Arc<DashMap<UserId, Arc<Person>>>,
    /// See [`Slots::stop_the_clock`].
    stopping: Arc<AtomicBool>,
}

impl std::fmt::Debug for Slots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slots")
            .field("available", &self.available())
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl Slots {
    /// Shelves of at most `limit` queues, kept in `store`.
    #[must_use]
    pub fn new(store: Arc<dyn ShelfStore>, limit: usize) -> Self {
        Self {
            store: Some(store),
            limit,
            people: Arc::default(),
            stopping: Arc::default(),
        }
    }

    /// Whether there is anywhere to keep a shelf.
    #[must_use]
    pub fn available(&self) -> bool {
        self.store.is_some()
    }

    /// Whether `other` keeps the same people apart as this does.
    #[must_use]
    pub fn same_locks(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.people, &other.people)
    }

    /// Hold `user`'s shelf, once nobody else does.
    ///
    /// # Errors
    ///
    /// [`CrackedError::NoDatabasePool`] without a store, the store's error, or
    /// a first read that took longer than a write may. After either, the same
    /// person is refused at once for [`LOAD_AGAIN_AFTER`].
    pub async fn open(&self, user: UserId) -> Result<SlotGuard, CrackedError> {
        let store = self.store.clone().ok_or(CrackedError::NoDatabasePool)?;
        // 🪤 Clone the lock out: a dashmap reference held across an await
        // deadlocks its shard.
        let person = self.people.entry(user).or_default().clone();
        let mut kept = person.shelf.clone().lock_owned().await;
        let shelf = match &*kept {
            Some(shelf) => shelf.clone(),
            None => {
                if person.failed_lately() {
                    return Err(CrackedError::Other(SHELF_READ_SLOW));
                }
                let read = tokio::time::timeout(STORE_LIMIT, store.load(user))
                    .await
                    .unwrap_or(Err(CrackedError::Other(SHELF_READ_SLOW)));
                let stored =
                    read.inspect_err(|_| *locked(&person.failed) = Some(Instant::now()))?;
                let shelf = Shelf::from_stored(user, self.limit, stored);
                person.note(&shelf);
                kept.insert(shelf).clone()
            },
        };
        Ok(SlotGuard {
            shelf,
            store,
            person,
            kept,
        })
    }

    /// Let the next [`Self::open`] of `user` read, whatever failed lately.
    pub(crate) fn forget_failed_read(&self, user: UserId) {
        if let Some(person) = self.people.get(&user) {
            *locked(&person.failed) = None;
        }
    }

    /// Everybody whose shelf in memory has an active queue: who, where and
    /// which. Waits for nobody, so a shelf that is held is left out.
    #[must_use]
    pub fn active(&self) -> Vec<(UserId, GuildId, Uuid)> {
        // 🪤 Collected first: no dashmap reference is held while the shelves
        // are tried.
        let people: Vec<(UserId, Arc<Person>)> = self
            .people
            .iter()
            .map(|p| (*p.key(), p.value().clone()))
            .collect();
        people
            .into_iter()
            .filter_map(|(user, person)| {
                let kept = person.shelf.try_lock().ok()?;
                let slot = kept.as_ref()?.slot()?;
                match slot.at {
                    Whereabouts::Active { guild, .. } => Some((user, guild, slot.id)),
                    Whereabouts::Parked { .. } => None,
                }
            })
            .collect()
    }

    /// Whose queues are finishing a song, and where. Those whose shelf is held
    /// are left out.
    #[must_use]
    pub fn finishing(&self) -> Vec<(UserId, GuildId)> {
        // 🪤 Collected first, as in `active`.
        let people: Vec<(UserId, Arc<Person>)> = self
            .people
            .iter()
            .map(|p| (*p.key(), p.value().clone()))
            .collect();
        people
            .into_iter()
            .filter_map(|(user, person)| {
                let kept = person.shelf.try_lock().ok()?;
                let (guild, _) = kept.as_ref()?.finishing()?;
                Some((user, guild))
            })
            .collect()
    }

    /// Hold `user`'s shelf once nobody else does, if it is in memory by then.
    /// It loads nothing.
    pub(crate) async fn open_loaded(&self, user: UserId) -> Option<SlotGuard> {
        let store = self.store.clone()?;
        // 🪤 As in `open`: no dashmap reference across the await.
        let person = self.people.get(&user)?.clone();
        let kept = person.shelf.clone().lock_owned().await;
        let shelf = kept.as_ref()?.clone();
        Some(SlotGuard {
            shelf,
            store,
            person,
            kept,
        })
    }

    /// Hold `user`'s shelf if it is in memory and nobody does. It loads
    /// nothing and waits for nobody.
    pub(crate) fn try_open(&self, user: UserId) -> Option<SlotGuard> {
        self.try_loaded(user).ok().flatten()
    }

    /// [`Self::try_open`], telling a held shelf from one that is not in memory.
    ///
    /// # Errors
    ///
    /// [`Held`] when somebody holds it.
    pub(crate) fn try_loaded(&self, user: UserId) -> Result<Option<SlotGuard>, Held> {
        let Some(store) = self.store.clone() else {
            return Ok(None);
        };
        let Some(person) = self.people.get(&user).map(|p| p.clone()) else {
            return Ok(None);
        };
        let kept = person.shelf.clone().try_lock_owned().map_err(|_| Held)?;
        Ok(kept.as_ref().cloned().map(|shelf| SlotGuard {
            shelf,
            store,
            person,
            kept,
        }))
    }

    /// A copy of `user`'s shelf in memory. It loads nothing and waits for
    /// nobody: `None` when the shelf is held or was never loaded.
    #[must_use]
    pub fn peek(&self, user: UserId) -> Option<Shelf> {
        let person = self.people.get(&user)?.clone();
        let kept = person.shelf.try_lock().ok()?;
        kept.clone()
    }

    /// Where `user`'s shelf in memory is active, as last kept. It waits for
    /// nobody and answers while the shelf is held, for a move or an add.
    #[must_use]
    pub fn in_slot(&self, user: UserId) -> InSlot {
        let Some(person) = self.people.get(&user).map(|p| p.clone()) else {
            return InSlot::Unread;
        };
        let at = locked(&person.at);
        *at
    }

    /// The process is about to end: no queue is saved for an absence from now
    /// on, so that what is written down for the restart stays true.
    pub fn stop_the_clock(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::stop_the_clock`] was called.
    #[must_use]
    pub fn clock_stopped(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Write `user`'s shelf as last kept, if it is unsaved, in a task of its
    /// own. It waits for no holder. One that already waits its turn will take
    /// this too, so writes do not pile up behind a store that is slow.
    pub(crate) fn write_later(&self, user: UserId) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let Some(person) = self.people.get(&user).map(|p| p.clone()) else {
            return;
        };
        if person.queued.swap(true, Ordering::SeqCst) {
            return;
        }
        tokio::spawn(async move {
            let _turn = person.writing.lock().await;
            // What is kept from here on needs a writer of its own.
            person.queued.store(false, Ordering::SeqCst);
            write_newest(store.as_ref(), &person).await;
        });
    }

    /// Write every unsaved shelf as last kept, held or not, [`FLUSH_AT_ONCE`]
    /// at a time, each after the write of it that is under way. Returns how
    /// many are still unsaved.
    pub async fn flush(&self) -> usize {
        let Some(store) = &self.store else { return 0 };
        // 🪤 Collected first: no dashmap reference is held across an await.
        let people: Vec<Arc<Person>> = self
            .people
            .iter()
            .filter(|p| p.unsaved())
            .map(|p| p.clone())
            .collect();
        futures::stream::iter(people)
            .for_each_concurrent(FLUSH_AT_ONCE, |person| async move {
                write(store.as_ref(), &person).await;
            })
            .await;
        self.people.iter().filter(|p| p.unsaved()).count()
    }
}

/// One person's shelf, held: a copy to change. [`Self::commit`] keeps the
/// changes; those never committed are forgotten on drop.
pub struct SlotGuard {
    shelf: Shelf,
    store: Arc<dyn ShelfStore>,
    person: Arc<Person>,
    /// Dropping this lets the next holder in.
    kept: OwnedMutexGuard<Option<Shelf>>,
}

impl SlotGuard {
    /// Make the shelf as it is now the one in memory, to be written.
    pub(crate) fn keep(&mut self) {
        *self.kept = Some(self.shelf.clone());
        self.person.note(&self.shelf);
        let mut latest = locked(&self.person.latest);
        latest.shelf = Some(self.shelf.clone());
        latest.revision += 1;
    }

    /// Keep the shelf as it is now, then write it. It is kept before the first
    /// wait, whatever becomes of the write. `false`: it is not stored yet. The
    /// shelf stays held until the answer: who must not make others wait for the
    /// database lets it go and has it written later.
    pub async fn commit(&mut self) -> bool {
        self.keep();
        write(self.store.as_ref(), &self.person).await
    }
}

impl Deref for SlotGuard {
    type Target = Shelf;

    fn deref(&self) -> &Shelf {
        &self.shelf
    }
}

impl DerefMut for SlotGuard {
    fn deref_mut(&mut self) -> &mut Shelf {
        &mut self.shelf
    }
}

#[cfg(any(test, feature = "test-support"))]
mod memory {
    use super::{Shelf, ShelfStore, StoredQueue};
    use async_trait::async_trait;
    use crack_common::errors::CrackedError;
    use serenity::all::UserId;
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex, MutexGuard, PoisonError,
        },
    };

    /// Shelves kept in memory, for tests. It can be told to fail.
    #[derive(Debug, Default)]
    pub struct MemoryShelfStore {
        rows: Mutex<HashMap<UserId, Vec<StoredQueue>>>,
        fail_load: AtomicBool,
        fail_save: AtomicBool,
        hang_load: AtomicBool,
        hang_save: AtomicBool,
    }

    impl MemoryShelfStore {
        /// The next load fails; the one after works again.
        pub fn fail_next_load(&self) {
            self.fail_load.store(true, Ordering::SeqCst);
        }

        /// The next save fails and keeps nothing.
        pub fn fail_next_save(&self) {
            self.fail_save.store(true, Ordering::SeqCst);
        }

        /// While `hang`, loads do not come back.
        pub fn hang_loads(&self, hang: bool) {
            self.hang_load.store(hang, Ordering::SeqCst);
        }

        /// While `hang`, saves do not come back, as with a database that is
        /// down. One still waiting when it ends goes through.
        pub fn hang_saves(&self, hang: bool) {
            self.hang_save.store(hang, Ordering::SeqCst);
        }

        /// What is stored for `owner`.
        #[must_use]
        pub fn stored(&self, owner: UserId) -> Vec<StoredQueue> {
            self.rows().get(&owner).cloned().unwrap_or_default()
        }

        fn rows(&self) -> MutexGuard<'_, HashMap<UserId, Vec<StoredQueue>>> {
            self.rows.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    fn told_to_fail(flag: &AtomicBool) -> Result<(), CrackedError> {
        if flag.swap(false, Ordering::SeqCst) {
            return Err(CrackedError::SQLX(sqlx::Error::PoolTimedOut));
        }
        Ok(())
    }

    async fn hang_while(flag: &AtomicBool) {
        while flag.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[async_trait]
    impl ShelfStore for MemoryShelfStore {
        async fn load(&self, owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
            told_to_fail(&self.fail_load)?;
            hang_while(&self.hang_load).await;
            Ok(self.stored(owner))
        }

        async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError> {
            told_to_fail(&self.fail_save)?;
            hang_while(&self.hang_save).await;
            self.rows().insert(shelf.owner(), shelf.stored());
            Ok(())
        }
    }
}
#[cfg(any(test, feature = "test-support"))]
pub use memory::MemoryShelfStore;

#[cfg(test)]
mod tests {
    use super::{
        Created, MemoryShelfStore, NoRoom, NotParked, NothingActive, NothingParked, Shelf,
        ShelfStore, SlotBusy, Slots, StoredQueue, SwitchRefused, Whereabouts, QUEUE_LIMIT,
    };
    use crate::saved_song::SavedSong;
    use crack_common::{
        errors::CrackedError,
        messages::{
            SHELF_NOTHING_ACTIVE, SHELF_NOTHING_PARKED, SHELF_NOT_PARKED, SHELF_NO_ROOM,
            SHELF_NO_SUCH_QUEUE, SHELF_SLOT_BUSY,
        },
    };
    use serenity::all::{GuildId, UserId};
    use std::{sync::Arc, time::Duration};
    use uuid::Uuid;

    const ME: UserId = UserId::new(7);
    const OTHER: UserId = UserId::new(8);
    const HERE: GuildId = GuildId::new(1);
    const LIMITS: [usize; 3] = [1, 2, 5];

    fn song(title: &str) -> SavedSong {
        SavedSong {
            title: Some(title.to_owned()),
            ..SavedSong::default()
        }
    }

    fn songs(titles: &[&str]) -> Vec<SavedSong> {
        titles.iter().map(|t| song(t)).collect()
    }

    fn ids(shelf: &Shelf) -> Vec<Uuid> {
        shelf.queues().map(|q| q.id).collect()
    }

    fn parked(shelf: &Shelf, id: Uuid) -> Vec<SavedSong> {
        match &shelf
            .queues()
            .find(|q| q.id == id)
            .expect("on the shelf")
            .at
        {
            Whereabouts::Parked { songs, .. } => songs.clone(),
            Whereabouts::Active { .. } => panic!("active"),
        }
    }

    /// The server the slot is active in.
    fn active_in(shelf: &Shelf) -> Option<GuildId> {
        match shelf.slot()?.at {
            Whereabouts::Active { guild, .. } => Some(guild),
            Whereabouts::Parked { .. } => None,
        }
    }

    /// A shelf whose slot is active, and that queue's id.
    fn active(limit: usize) -> (Shelf, Uuid) {
        let mut shelf = Shelf::new(ME, limit);
        let id = shelf.create(Some("now".into())).unwrap().id;
        shelf.add(id, songs(&["a"])).unwrap();
        assert_eq!(shelf.take(HERE), Ok(songs(&["a"])));
        (shelf, id)
    }

    #[test]
    fn a_new_queue_goes_in_front_and_over_the_limit_the_last_falls_off() {
        for limit in LIMITS {
            let mut shelf = Shelf::new(ME, limit);
            let mut made = Vec::new();
            for i in 0..limit + 2 {
                let Created { id, fell_off } = shelf.create(None).unwrap();
                made.insert(0, id);
                let fallen: Vec<Uuid> = fell_off.iter().map(|q| q.id).collect();
                let expected = if i < limit {
                    vec![]
                } else {
                    vec![made.pop().unwrap()]
                };
                assert_eq!(fallen, expected, "limit {limit}, queue {i}");
                assert_eq!(ids(&shelf), made, "limit {limit}, queue {i}");
                assert_eq!(shelf.slot().unwrap().id, id);
                assert_eq!(parked(&shelf, id), vec![]);
            }
        }
    }

    #[test]
    fn a_new_queue_never_displaces_an_active_one() {
        for limit in [2, 5] {
            let (mut shelf, first) = active(limit);
            for _ in 0..limit + 1 {
                let made = shelf.create(None).unwrap().id;
                assert_eq!(ids(&shelf)[..2], [first, made], "limit {limit}");
                assert!(ids(&shelf).len() <= limit);
            }
            assert_eq!(active_in(&shelf), Some(HERE));
        }
        let (mut shelf, first) = active(1);
        assert_eq!(shelf.create(Some("late".into())), Err(NoRoom));
        assert_eq!(ids(&shelf), [first]);
    }

    #[test]
    fn a_shelf_holds_at_least_one_queue() {
        let mut shelf = Shelf::new(ME, 0);
        let id = shelf.create(None).unwrap().id;
        assert_eq!(ids(&shelf), [id]);
    }

    #[test]
    fn a_queue_is_renamed_and_destroyed() {
        let (mut shelf, first) = active(2);
        let second = shelf.create(None).unwrap().id;
        assert!(shelf.rename(second, Some("later".into())));
        assert!(shelf.rename(first, None));
        assert!(!shelf.rename(Uuid::new_v4(), Some("nobody".into())));
        let names: Vec<_> = shelf.queues().map(|q| q.name.clone()).collect();
        assert_eq!(names, [None, Some("later".to_owned())]);

        assert_eq!(shelf.destroy(Uuid::new_v4()), None);
        assert_eq!(shelf.destroy(first).map(|q| q.id), Some(first));
        assert_eq!(ids(&shelf), [second]);
        assert_eq!(shelf.slot().unwrap().id, second);
    }

    #[test]
    fn switch_brings_a_queue_forward_and_keeps_the_others_in_order() {
        let mut shelf = Shelf::new(ME, 5);
        let a = shelf.create(None).unwrap().id;
        let b = shelf.create(None).unwrap().id;
        let c = shelf.create(None).unwrap().id;
        assert_eq!(shelf.switch(a), Ok(()));
        assert_eq!(ids(&shelf), [a, c, b]);
        assert_eq!(shelf.switch(Uuid::new_v4()), Err(SwitchRefused::Unknown));
        assert_eq!(ids(&shelf), [a, c, b]);
    }

    #[test]
    fn an_active_slot_is_not_switched_away() {
        let (mut shelf, first) = active(2);
        let second = shelf.create(None).unwrap().id;
        for id in [second, first, Uuid::new_v4()] {
            assert_eq!(shelf.switch(id), Err(SwitchRefused::SlotBusy));
        }
        assert_eq!(ids(&shelf), [first, second]);
    }

    #[test]
    fn songs_are_added_and_removed_only_while_parked() {
        let (mut shelf, first) = active(2);
        let second = shelf.create(None).unwrap().id;
        shelf.add(second, songs(&["x", "y"])).unwrap();
        shelf.add(second, songs(&["z"])).unwrap();
        assert_eq!(parked(&shelf, second), songs(&["x", "y", "z"]));

        assert_eq!(shelf.remove(second, 1, &song("x")), Ok(false));
        assert_eq!(shelf.remove(second, 9, &song("x")), Ok(false));
        assert_eq!(shelf.remove(second, 1, &song("y")), Ok(true));
        assert_eq!(parked(&shelf, second), songs(&["x", "z"]));

        for id in [first, Uuid::new_v4()] {
            assert_eq!(shelf.add(id, songs(&["n"])), Err(NotParked));
            assert_eq!(shelf.remove(id, 0, &song("a")), Err(NotParked));
        }

        // Emptied by hand, a queue stays.
        assert_eq!(shelf.remove(second, 0, &song("x")), Ok(true));
        assert_eq!(shelf.remove(second, 0, &song("z")), Ok(true));
        assert_eq!(ids(&shelf), [first, second]);
    }

    #[test]
    fn take_activates_the_slot_and_park_brings_the_songs_back() {
        let (mut shelf, first) = active(2);
        assert_eq!(active_in(&shelf), Some(HERE));
        assert_eq!(shelf.take(HERE), Err(NothingParked));
        assert_eq!(shelf.park(songs(&["b", "c"])), Ok(()));
        assert_eq!(parked(&shelf, first), songs(&["b", "c"]));
        assert_eq!(shelf.slot().unwrap().name.as_deref(), Some("now"));
        assert_eq!(shelf.park(songs(&["d"])), Err(NothingActive));
        assert_eq!(parked(&shelf, first), songs(&["b", "c"]));
    }

    #[test]
    fn parking_nothing_drops_the_queue_and_the_next_takes_the_slot() {
        for limit in LIMITS {
            let (mut shelf, _) = active(limit);
            let next = shelf.create(None).ok().map(|made| made.id);
            assert_eq!(shelf.park(vec![]), Ok(()));
            let left: Vec<Uuid> = next.into_iter().collect();
            assert_eq!(left.len(), usize::from(limit > 1), "limit {limit}");
            assert_eq!(ids(&shelf), left, "limit {limit}");
            assert_eq!(shelf.slot().map(|q| q.id), left.first().copied());
        }
    }

    #[test]
    fn there_is_nothing_to_take_from_an_empty_shelf_or_queue() {
        let mut shelf = Shelf::new(ME, 2);
        assert_eq!(shelf.take(HERE), Err(NothingParked));
        assert_eq!(shelf.park(songs(&["a"])), Err(NothingActive));
        shelf.create(None).unwrap();
        assert_eq!(shelf.take(HERE), Err(NothingParked));
        assert_eq!(
            shelf.slot().unwrap().at,
            Whereabouts::Parked {
                songs: vec![],
                was_in: None,
                finishing: None
            }
        );
    }

    #[test]
    fn a_row_that_was_active_loads_parked_with_its_songs() {
        let stored = StoredQueue {
            id: Uuid::new_v4(),
            name: Some("n".into()),
            songs: songs(&["a", "b"]),
            guild_id: Some(HERE),
        };
        let shelf = Shelf::from_stored(ME, 2, vec![stored.clone()]);
        assert_eq!(parked(&shelf, stored.id), songs(&["a", "b"]));
        assert_eq!(shelf.stored()[0].guild_id, None);
    }

    const THERE: GuildId = GuildId::new(2);

    fn was_in(shelf: &Shelf, id: Uuid) -> Option<GuildId> {
        match shelf
            .queues()
            .find(|q| q.id == id)
            .expect("on the shelf")
            .at
        {
            Whereabouts::Parked { was_in, .. } => was_in,
            Whereabouts::Active { .. } => panic!("active"),
        }
    }

    /// A shelf as a new process finds it: a queue that was active in [`HERE`]
    /// in the slot, and a parked one behind. Their ids.
    fn found() -> (Shelf, Uuid, Uuid) {
        found_holding(&["a"])
    }

    /// [`found`] with `titles` in the queue that was active.
    fn found_holding(titles: &[&str]) -> (Shelf, Uuid, Uuid) {
        let mut before = Shelf::new(ME, 2);
        let first = before.create(Some("now".into())).unwrap().id;
        before.add(first, songs(titles)).unwrap();
        before.take(HERE).unwrap();
        let second = before.create(None).unwrap().id;
        before.add(second, songs(&["x"])).unwrap();
        (Shelf::from_stored(ME, 2, before.stored()), first, second)
    }

    #[test]
    fn a_row_that_was_active_says_where_it_was() {
        let (shelf, first, second) = found();
        assert_eq!(was_in(&shelf, first), Some(HERE));
        assert_eq!(was_in(&shelf, second), None);
        assert_eq!(parked(&shelf, first), songs(&["a"]));
    }

    #[test]
    fn a_change_to_a_queue_forgets_where_it_was() {
        type Change = fn(&mut Shelf, Uuid, Uuid);
        let changes: [(&str, Change); 5] = [
            ("add", |s, first, _| s.add(first, songs(&["b"])).unwrap()),
            ("remove", |s, first, _| {
                assert_eq!(s.remove(first, 1, &song("b")), Ok(true));
            }),
            ("rename", |s, first, _| assert!(s.rename(first, None))),
            ("take and park", |s, _, _| {
                let taken = s.take(THERE).unwrap();
                s.park(taken).unwrap();
            }),
            ("switch away and back", |s, first, second| {
                s.switch(second).unwrap();
                assert_eq!(was_in(s, first), None, "switched away");
                s.switch(first).unwrap();
            }),
        ];
        for (name, change) in changes {
            let (mut shelf, first, second) = found_holding(&["a", "b"]);
            change(&mut shelf, first, second);
            assert_eq!(was_in(&shelf, first), None, "{name}");
            assert!(!shelf.reactivate(first, HERE), "{name}");
        }
    }

    #[test]
    fn what_changes_nothing_keeps_where_a_queue_was() {
        let (mut shelf, first, second) = found();
        assert_eq!(shelf.remove(first, 0, &song("other")), Ok(false));
        assert_eq!(shelf.switch(Uuid::new_v4()), Err(SwitchRefused::Unknown));
        assert!(shelf.rename(second, Some("other".into())));
        shelf.add(second, songs(&["y"])).unwrap();
        assert_eq!(was_in(&shelf, first), Some(HERE));
    }

    #[test]
    fn a_queue_goes_back_to_where_it_was_from_behind_too() {
        let (mut shelf, first, second) = found();
        // A new queue goes in front of it.
        let new = shelf.create(None).unwrap().id;
        assert_eq!(ids(&shelf), [new, first]);
        assert!(!ids(&shelf).contains(&second));
        assert!(shelf.reactivate(first, HERE));
        assert_eq!(ids(&shelf), [first, new]);
        let at = Whereabouts::Active {
            guild: HERE,
            last: songs(&["a"]),
        };
        assert_eq!(shelf.slot().unwrap().at, at);
    }

    #[test]
    fn only_the_queue_that_was_there_is_reactivated() {
        let (shelf, first, second) = found();
        for (id, guild) in [(second, HERE), (first, THERE), (Uuid::new_v4(), HERE)] {
            let mut tried = shelf.clone();
            assert!(!tried.reactivate(id, guild));
            assert_eq!(tried, shelf);
        }
    }

    #[test]
    fn nothing_is_reactivated_while_another_queue_is_active() {
        let (mut shelf, first, _) = found();
        shelf.start(None, THERE).unwrap();
        assert_eq!(was_in(&shelf, first), Some(HERE));
        let before = shelf.clone();
        assert!(!shelf.reactivate(first, HERE));
        assert_eq!(shelf, before);
    }

    #[test]
    fn a_queue_that_went_back_says_so_until_it_is_parked() {
        let (mut shelf, first, _) = found();
        assert_eq!(shelf.came_back(), None);
        assert!(shelf.reactivate(first, HERE));
        assert_eq!(shelf.came_back(), Some(first));
        shelf.park(songs(&["a"])).unwrap();
        assert_eq!(shelf.came_back(), None);
    }

    #[test]
    fn the_songs_last_seen_are_refreshed_while_active() {
        let (mut shelf, first) = active(2);
        assert!(!shelf.seen(songs(&["a"])));
        assert!(shelf.seen(songs(&["a", "b"])));
        assert_eq!(shelf.stored()[0].songs, songs(&["a", "b"]));
        assert!(!shelf.seen(songs(&["a", "b"])));
        assert_eq!(active_in(&shelf), Some(HERE));
        shelf.park(songs(&["c"])).unwrap();
        assert!(!shelf.seen(songs(&["d"])));
        assert_eq!(parked(&shelf, first), songs(&["c"]));
        assert!(!Shelf::new(ME, 2).seen(songs(&["d"])));
    }

    #[tokio::test]
    async fn everybody_with_an_active_queue_is_listed() {
        const THIRD: UserId = UserId::new(9);
        let (_, slots) = slots();
        assert_eq!(slots.active(), vec![]);
        let mut made = Vec::new();
        for (user, guild) in [(ME, HERE), (OTHER, THERE)] {
            let mut guard = slots.open(user).await.unwrap();
            made.push((user, guild, guard.start(None, guild).unwrap()));
            guard.commit().await;
        }
        // A parked queue is not listed.
        let mut third = slots.open(THIRD).await.unwrap();
        third.create(None).unwrap();
        third.commit().await;
        drop(third);

        let listed = || {
            let mut all = slots.active();
            all.sort_by_key(|(user, ..)| *user);
            all
        };
        assert_eq!(listed(), made);
        let held = slots.open(ME).await.unwrap();
        assert_eq!(listed(), made[1..]);
        drop(held);
        assert_eq!(listed(), made);
    }

    #[tokio::test]
    async fn a_peek_copies_what_is_in_memory_and_loads_nothing() {
        let (store, before) = slots();
        let mut guard = before.open(ME).await.unwrap();
        let id = guard.create(None).unwrap().id;
        guard.commit().await;
        assert_eq!(before.peek(ME), None, "held");
        drop(guard);
        assert_eq!(before.peek(ME).map(|s| ids(&s)), Some(vec![id]));
        assert_eq!(before.peek(OTHER), None);

        let after = Slots::new(store.clone(), QUEUE_LIMIT);
        store.fail_next_load();
        assert_eq!(after.peek(ME), None);
        assert!(after.open(ME).await.is_err(), "the peek loaded");
        assert_eq!(after.peek(ME), None);
    }

    #[test]
    fn a_stored_shelf_names_the_server_of_an_active_queue() {
        let (mut shelf, first) = active(2);
        let second = shelf.create(Some("later".into())).unwrap().id;
        shelf.add(second, songs(&["x"])).unwrap();
        assert_eq!(
            shelf.stored(),
            vec![
                StoredQueue {
                    id: first,
                    name: Some("now".into()),
                    songs: songs(&["a"]),
                    guild_id: Some(HERE),
                },
                StoredQueue {
                    id: second,
                    name: Some("later".into()),
                    songs: songs(&["x"]),
                    guild_id: None,
                },
            ]
        );
    }

    /// A new queue costs one, however far over its limit the shelf is.
    #[test]
    fn a_shelf_over_a_lowered_limit_loses_one_queue_to_the_next_create() {
        let mut wide = Shelf::new(ME, 5);
        let made: Vec<Uuid> = (0..4).map(|_| wide.create(None).unwrap().id).collect();
        let mut shelf = Shelf::from_stored(ME, 2, wide.stored());
        assert_eq!(ids(&shelf).len(), 4);
        let Created { id, fell_off } = shelf.create(None).unwrap();
        assert_eq!(ids(&shelf), [id, made[3], made[2], made[1]]);
        let fallen: Vec<Uuid> = fell_off.iter().map(|q| q.id).collect();
        assert_eq!(fallen, [made[0]]);
    }

    #[test]
    fn an_empty_queue_in_the_slot_is_started_as_it_is() {
        for limit in LIMITS {
            let mut shelf = Shelf::new(ME, limit);
            let id = shelf.create(Some("new".into())).unwrap().id;
            assert_eq!(shelf.start(None, HERE), Ok(id));
            assert_eq!(active_in(&shelf), Some(HERE));
            assert_eq!(shelf.slot().unwrap().name.as_deref(), Some("new"));
            assert_eq!(ids(&shelf), [id]);
        }
    }

    #[test]
    fn a_started_queue_is_active_in_front_and_the_parked_one_moves_back() {
        for limit in LIMITS {
            let mut shelf = Shelf::new(ME, limit);
            let old = shelf.create(Some("old".into())).unwrap().id;
            shelf.add(old, songs(&["a"])).unwrap();
            let id = shelf.start(Some("new".into()), HERE).unwrap();
            assert_eq!(shelf.slot().unwrap().id, id);
            assert_eq!(active_in(&shelf), Some(HERE));
            // Nothing is dropped by starting, even over the limit.
            assert_eq!(ids(&shelf), [id, old]);
            let fallen: Vec<Uuid> = shelf.trim().iter().map(|q| q.id).collect();
            if limit == 1 {
                assert_eq!(fallen, [old]);
                assert_eq!(ids(&shelf), [id]);
            } else {
                assert_eq!(fallen, Vec::<Uuid>::new());
                assert_eq!(parked(&shelf, old), songs(&["a"]));
            }
            let before = shelf.clone();
            assert_eq!(shelf.start(None, HERE), Err(SlotBusy));
            assert_eq!(shelf, before);
        }
    }

    #[test]
    fn a_used_up_queue_gives_the_slot_to_the_next_one() {
        let (mut shelf, first) = active(2);
        let second = shelf.create(None).unwrap().id;
        assert_eq!(shelf.used_up(), Ok(()));
        assert_eq!(ids(&shelf), [second]);
        assert_eq!(parked(&shelf, second), vec![]);
        assert_ne!(first, second);
        assert_eq!(shelf.used_up(), Err(NothingActive));
        assert_eq!(ids(&shelf), [second]);
    }

    fn slots() -> (Arc<MemoryShelfStore>, Slots) {
        let store = Arc::new(MemoryShelfStore::default());
        let slots = Slots::new(store.clone(), QUEUE_LIMIT);
        (store, slots)
    }

    /// Long enough for a task that is not locked out to finish.
    const SOON: Duration = Duration::from_millis(200);

    #[tokio::test]
    async fn without_a_store_there_is_no_slot() {
        let slots = Slots::default();
        assert!(!slots.available());
        assert_eq!(
            slots.open(ME).await.err(),
            Some(CrackedError::NoDatabasePool)
        );
    }

    #[tokio::test]
    async fn a_commit_is_kept_and_a_drop_without_one_is_forgotten() {
        let (store, slots) = slots();
        assert!(slots.available());
        let mut guard = slots.open(ME).await.unwrap();
        assert_eq!(guard.owner(), ME);
        let kept = guard.create(Some("kept".into())).unwrap().id;
        assert!(guard.commit().await);
        guard.create(Some("forgotten".into())).unwrap();
        drop(guard);
        assert_eq!(ids(&slots.open(ME).await.unwrap()), [kept]);
        assert_eq!(store.stored(ME).len(), 1);
    }

    #[tokio::test]
    async fn what_was_committed_stays_as_it_was_for_the_next_holder() {
        let (_, slots) = slots();
        let mut guard = slots.open(ME).await.unwrap();
        let first = guard.create(Some("now".into())).unwrap().id;
        guard.add(first, songs(&["a"])).unwrap();
        guard.take(HERE).unwrap();
        assert!(guard.commit().await);
        guard.park(songs(&["forgotten"])).unwrap();
        drop(guard);

        let mut guard = slots.open(ME).await.unwrap();
        assert_eq!(active_in(&guard), Some(HERE));
        let second = guard.create(None).unwrap().id;
        assert_eq!(ids(&guard), [first, second]);
        assert_eq!(guard.switch(second), Err(SwitchRefused::SlotBusy));
        assert_eq!(guard.park(songs(&["b"])), Ok(()));
        assert_eq!(parked(&guard, first), songs(&["b"]));
    }

    #[tokio::test]
    async fn a_commit_that_is_not_stored_is_kept_and_written_later() {
        let (store, slots) = slots();
        let mut guard = slots.open(ME).await.unwrap();
        let first = guard.create(None).unwrap().id;
        store.fail_next_save();
        assert!(!guard.commit().await);
        assert_eq!(store.stored(ME), vec![]);
        drop(guard);

        let guard = slots.open(ME).await.unwrap();
        assert_eq!(ids(&guard), [first]);
        // Held or not, a flush writes what was kept.
        store.fail_next_save();
        assert_eq!(slots.flush().await, 1);
        assert_eq!(store.stored(ME), vec![]);
        drop(guard);
        assert_eq!(slots.flush().await, 0);
        assert_eq!(store.stored(ME)[0].id, first);
        // Nothing left to write.
        store.fail_next_save();
        assert_eq!(slots.flush().await, 0);
    }

    #[tokio::test]
    async fn a_flush_writes_everyone_it_can() {
        let (store, slots) = slots();
        for user in [ME, OTHER] {
            let mut guard = slots.open(user).await.unwrap();
            guard.create(None).unwrap();
            store.fail_next_save();
            assert!(!guard.commit().await);
        }
        let held = slots.open(ME).await.unwrap();
        let flushed = tokio::time::timeout(SOON, slots.flush()).await;
        assert_eq!(flushed.expect("waited for a held shelf"), 0);
        assert_eq!((store.stored(ME).len(), store.stored(OTHER).len()), (1, 1));
        drop(held);
        assert_eq!(Slots::default().flush().await, 0);
    }

    #[tokio::test]
    async fn a_new_process_parks_what_has_songs_and_forgets_the_rest() {
        let (store, before) = slots();
        let mut guard = before.open(ME).await.unwrap();
        // One that was started and never loaded: no songs to fall back on.
        guard.start(None, HERE).unwrap();
        let empty = guard.create(Some("empty".into())).unwrap().id;
        assert!(guard.commit().await);
        drop(guard);

        let after = Slots::new(store, QUEUE_LIMIT);
        let guard = after.open(ME).await.unwrap();
        assert_eq!(ids(&guard), [empty]);
        assert_eq!(parked(&guard, empty), vec![]);
    }

    #[tokio::test]
    async fn an_active_queue_is_found_parked_with_the_songs_it_took() {
        let (store, before) = slots();
        let mut guard = before.open(ME).await.unwrap();
        let active = guard.create(Some("now".into())).unwrap().id;
        guard.add(active, songs(&["a", "b"])).unwrap();
        guard.take(HERE).unwrap();
        assert!(guard.commit().await);
        // A later commit, with the queue still active, keeps them.
        let behind = guard.create(None).unwrap().id;
        assert!(guard.rename(behind, Some("behind".into())));
        assert!(guard.commit().await);
        drop(guard);
        let row = &store.stored(ME)[0];
        assert_eq!(row.guild_id, Some(HERE));
        assert_eq!(row.songs, songs(&["a", "b"]));

        let after = Slots::new(store, QUEUE_LIMIT);
        let guard = after.open(ME).await.unwrap();
        assert_eq!(ids(&guard), [active, behind]);
        assert_eq!(parked(&guard, active), songs(&["a", "b"]));
        assert_eq!(guard.slot().unwrap().name.as_deref(), Some("now"));
    }

    /// A store whose writes never come back.
    struct Hung;

    #[async_trait::async_trait]
    impl super::ShelfStore for Hung {
        async fn load(&self, _owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
            Ok(Vec::new())
        }

        async fn save(&self, _shelf: &Shelf) -> Result<(), CrackedError> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_hangs_counts_as_failed_and_lets_the_shelf_go() {
        const LONG: Duration = Duration::from_secs(60);
        let slots = Slots::new(Arc::new(Hung), QUEUE_LIMIT);
        let mut guard = slots.open(ME).await.unwrap();
        let id = guard.create(None).unwrap().id;
        let started = tokio::time::Instant::now();
        let committed = tokio::time::timeout(LONG, guard.commit()).await;
        assert!(!committed.expect("the write was waited for"));
        assert_eq!(started.elapsed().as_secs(), 5);
        drop(guard);

        // A flush gives up the same way, and the shelf stays unsaved.
        let flushed = tokio::time::timeout(LONG, slots.flush()).await;
        assert_eq!(flushed.expect("the flush was waited for"), 1);
        assert_eq!(ids(&slots.open(ME).await.unwrap()), [id]);
    }

    /// `ME`'s shelf in memory, with one queue kept and its write under way.
    async fn kept_while_the_store_hangs() -> (Arc<MemoryShelfStore>, Slots, Uuid) {
        let (store, slots) = slots();
        let mut guard = slots.open(ME).await.unwrap();
        store.hang_saves(true);
        let id = guard.create(None).unwrap().id;
        guard.keep();
        slots.write_later(ME);
        drop(guard);
        tokio::time::sleep(SOON).await;
        (store, slots, id)
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_holds_neither_the_shelf_nor_a_later_change() {
        let (store, slots, first) = kept_while_the_store_hangs().await;
        let began = tokio::time::Instant::now();
        let mut guard = slots.open(ME).await.unwrap();
        let second = guard.create(None).unwrap().id;
        guard.keep();
        slots.write_later(ME);
        drop(guard);
        assert_eq!(ids(&slots.open(ME).await.unwrap()), [second, first]);
        assert_eq!(began.elapsed(), Duration::ZERO, "waited for the store");

        store.hang_saves(false);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let stored: Vec<Uuid> = store.stored(ME).iter().map(|q| q.id).collect();
        assert_eq!(stored, [second, first]);
        assert_eq!(slots.flush().await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_flush_writes_the_newest_of_a_shelf_that_is_held() {
        let (store, slots, first) = kept_while_the_store_hangs().await;
        let mut guard = slots.open(ME).await.unwrap();
        let second = guard.create(None).unwrap().id;
        guard.keep();
        store.hang_saves(false);
        assert_eq!(slots.flush().await, 0);
        let stored: Vec<Uuid> = store.stored(ME).iter().map(|q| q.id).collect();
        assert_eq!(stored, [second, first]);
        drop(guard);
    }

    /// Writes take a second each; notes how many of one owner ran at once.
    #[derive(Default)]
    struct Ordered {
        writing: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
        saved: std::sync::Mutex<Vec<usize>>,
    }

    #[async_trait::async_trait]
    impl super::ShelfStore for Ordered {
        async fn load(&self, _owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
            Ok(Vec::new())
        }

        async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.writing.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.writing.fetch_sub(1, SeqCst);
            self.saved.lock().unwrap().push(shelf.queues().count());
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_persons_writes_never_overlap_and_the_newest_lands_last() {
        let store = Arc::new(Ordered::default());
        let slots = Slots::new(store.clone(), 100);
        let keep = async || {
            let mut guard = slots.open(ME).await.unwrap();
            guard.create(None).unwrap();
            guard.keep();
            slots.write_later(ME);
        };
        keep().await;
        tokio::time::sleep(SOON).await;
        let began = tokio::time::Instant::now();
        for _ in 0..5 {
            keep().await;
        }
        assert_eq!(began.elapsed(), Duration::ZERO);
        assert_eq!(slots.flush().await, 0);
        assert_eq!(store.most.load(std::sync::atomic::Ordering::SeqCst), 1);
        // One under way, then one with the newest: none piled up.
        assert_eq!(*store.saved.lock().unwrap(), [1, 6]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_read_that_failed_is_not_waited_for_again_for_a_while() {
        const AGAIN: Duration = Duration::from_secs(30);
        let (store, slots) = slots();
        store.hang_loads(true);
        let began = tokio::time::Instant::now();
        assert!(slots.open(ME).await.is_err());
        assert_eq!(began.elapsed(), Duration::from_secs(5));
        let began = tokio::time::Instant::now();
        assert!(slots.open(ME).await.is_err());
        assert_eq!(began.elapsed(), Duration::ZERO);
        // Another person's is read.
        assert!(slots.open(OTHER).await.is_err());
        assert_eq!(began.elapsed(), Duration::from_secs(5));
        store.hang_loads(false);
        tokio::time::sleep(AGAIN - Duration::from_secs(6)).await;
        assert!(slots.open(ME).await.is_err(), "not yet");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(slots.open(ME).await.is_ok());
    }

    #[test]
    fn a_refusal_reaches_the_person_in_words() {
        for (refused, words) in [
            (SwitchRefused::SlotBusy.into(), SHELF_SLOT_BUSY),
            (SwitchRefused::Unknown.into(), SHELF_NO_SUCH_QUEUE),
            (NotParked.into(), SHELF_NOT_PARKED),
            (NothingActive.into(), SHELF_NOTHING_ACTIVE),
            (NothingParked.into(), SHELF_NOTHING_PARKED),
            (NoRoom.into(), SHELF_NO_ROOM),
        ] {
            let refused: CrackedError = refused;
            assert_eq!(refused.to_string(), words);
        }
        assert_eq!(NoRoom.to_string(), SHELF_NO_ROOM);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_load_lets_the_next_one_in() {
        let (store, slots) = slots();
        store.fail_next_load();
        assert!(slots.open(ME).await.is_err());
        tokio::time::sleep(Duration::from_secs(30)).await;
        let opened = tokio::time::timeout(SOON, slots.open(ME)).await;
        assert!(opened.expect("still locked").is_ok());
    }

    #[tokio::test]
    async fn one_person_waits_their_turn_and_two_people_do_not() {
        let (_, slots) = slots();
        let mut first = slots.open(ME).await.unwrap();
        let other = tokio::time::timeout(SOON, slots.open(OTHER)).await;
        assert!(other.expect("another person waited").is_ok());

        let clone = slots.clone();
        let second = tokio::spawn(async move { clone.open(ME).await.unwrap() });
        tokio::time::sleep(SOON).await;
        assert!(!second.is_finished(), "the same person did not wait");

        let id = first.create(None).unwrap().id;
        assert!(first.commit().await);
        drop(first);
        let second = tokio::time::timeout(SOON, second)
            .await
            .expect("never let in")
            .unwrap();
        assert_eq!(ids(&second), [id], "it reads after the first is done");
    }

    /// Counts the writes under way; one owner's never ends.
    #[derive(Default)]
    struct SlowStore {
        now: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
        saved: std::sync::atomic::AtomicUsize,
        stuck: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl ShelfStore for SlowStore {
        async fn load(&self, _: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
            Ok(Vec::new())
        }

        async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.now.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            if shelf.owner() == ME && self.stuck.load(SeqCst) {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.now.fetch_sub(1, SeqCst);
            self.saved.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    /// Twenty unsaved shelves, the first of them `ME`'s.
    async fn unsaved(store: &Arc<SlowStore>) -> Slots {
        let slots = Slots::new(store.clone(), QUEUE_LIMIT);
        let others = (1..20).map(|n| UserId::new(1000 + n));
        for who in std::iter::once(ME).chain(others) {
            let mut slot = slots.open(who).await.unwrap();
            slot.create(None).unwrap();
            slot.keep();
        }
        slots
    }

    #[tokio::test(start_paused = true)]
    async fn a_flush_writes_eight_shelves_at_once() {
        let store = Arc::new(SlowStore::default());
        let slots = unsaved(&store).await;
        assert_eq!(slots.flush().await, 0);
        assert_eq!(store.most.load(std::sync::atomic::Ordering::SeqCst), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn one_stuck_write_holds_up_no_other() {
        let store = Arc::new(SlowStore::default());
        let slots = unsaved(&store).await;
        store.stuck.store(true, std::sync::atomic::Ordering::SeqCst);
        let cut = tokio::time::timeout(Duration::from_secs(1), slots.flush()).await;
        assert!(cut.is_err(), "the stuck one is still being written");
        assert_eq!(store.saved.load(std::sync::atomic::Ordering::SeqCst), 19);
    }
}
