//! A guild's queue: our own list of tracks, deciding what plays next, with a
//! [`Player`] underneath that only plays what it is told.
//!
//! 🔑 Every change is synchronous: it edits the list under one `std` lock and,
//! still under that lock, pushes the commands the player now needs onto an
//! unbounded channel (`reconcile`). A driver task runs those commands against
//! the player in order and turns the player's events back into list changes;
//! a listener task announces what ended. So a change never waits on the
//! player, and the player's order is the order of the changes.

use crate::music::{
    audit::Actor,
    ops::TRACK_INFO_TIMEOUT,
    play_order::{play_order, PlayMode},
    player::{
        PlayLink, PlayRequest, PlaySource, Player, PlayerEvent, PlayerFactory, Progress, Warm,
    },
    playing::{QueueListener, TrackListener},
    queue::preload_from_metadata,
    turn::Turn,
    view::{
        BlockView, EndKind, Ending, Left, Playback, QueueEntry, QueueView, Requester, SeekOutcome,
        SignalKind, Standing, TrackEnded, TrackGone, TrackSignal, Watch,
    },
    voice::{Voice, Voices},
};
use crack_common::failure::FailReason;
use crack_types::QueryType;
use dashmap::DashMap;
use futures::FutureExt;
use rand::RngExt;
use serenity::all::{ChannelId, GuildId, UserId};
use songbird::input::AuxMetadata;
use std::{
    any::Any,
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

mod clock;
mod lift;
use clock::Clock;
pub use lift::{Lifted, PutDown};

/// One entry to add: what readers see, and how to play it.
pub struct NewEntry {
    pub entry: QueueEntry,
    pub source: PlaySource,
}

/// What one request is, when it queues its tracks.
pub struct NewBlock {
    pub owner: Requester,
    pub label: String,
    /// More tracks may follow through [`GuildQueue::append_to`].
    pub loading: bool,
}

impl NewBlock {
    /// The default description of `entries`: owned by the first one's
    /// requester (autoplay's if it has none), labelled with its title, else
    /// its link, else "track"; not loading.
    #[must_use]
    pub fn of(entries: &[NewEntry]) -> Self {
        let first = entries.first().map(|n| &n.entry);
        Self {
            owner: first.and_then(|e| e.requester).unwrap_or(Requester::Auto),
            label: first
                .and_then(|e| e.title().or_else(|| e.url()))
                .unwrap_or("track")
                .to_string(),
            loading: false,
        }
    }
}

/// Where a reserved place goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// After everything queued.
    Back,
    /// As the next to play (in `round_robin`, in front of the owner's own
    /// lane).
    Next,
}

/// Set when a place still being looked up is lifted out with its owner's
/// queue, to tell that from a place removed. It outlives the place.
#[derive(Debug, Default, Clone)]
pub struct MovedMark(Arc<AtomicBool>);

impl MovedMark {
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A place held in the queue for a track still being resolved. Dropping it
/// without a fill gives the place up, so a resolve that fails, panics or is
/// cancelled leaves nothing behind.
#[derive(Debug)]
pub struct Reservation {
    queue: Arc<GuildQueue>,
    id: Uuid,
    block: Uuid,
    at: Place,
    moved: MovedMark,
}

impl Reservation {
    /// The id of the entry, which the filled track keeps.
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// The block the entry was reserved in.
    #[must_use]
    pub fn block(&self) -> Uuid {
        self.block
    }

    /// Whether the place left with its owner's queue: see [`MovedMark`].
    #[must_use]
    pub fn moved(&self) -> MovedMark {
        self.moved.clone()
    }

    /// Where the place was asked for.
    #[must_use]
    pub fn at(&self) -> Place {
        self.at
    }

    /// Whether the queue is playing nothing and waits for this place: its
    /// track starts the moment it is filled.
    #[must_use]
    pub fn starts_now(&self) -> bool {
        let st = self.queue.st();
        st.playing.is_none() && st.entries.front().is_some_and(|i| i.entry.id == self.id)
    }

    pub(crate) fn queue(&self) -> &Arc<GuildQueue> {
        &self.queue
    }
}

impl Drop for Reservation {
    /// 🔑 Only a still-pending entry is removed: after a fill, or after the
    /// entry was removed by someone else, this does nothing.
    fn drop(&mut self) {
        // A poisoned lock must not turn a drop into a second panic.
        let mut st = self
            .queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.queue.fail_in(&mut st, self.id);
    }
}

/// How many played tracks the queue keeps, across all its blocks.
pub const PLAYED_CAP: usize = 200;

/// A track a block has played: what readers saw, and how to play it again.
struct Played {
    entry: QueueEntry,
    link: PlayLink,
}

/// The record of what one request queued; its tracks are the items that carry
/// its id.
struct Block {
    id: Uuid,
    owner: Requester,
    label: String,
    loading: bool,
    /// The block plays in list order: set for a list's block, cleared when the
    /// block is shuffled or an entry is moved into, out of or within it.
    /// Removal keeps it.
    ordered: bool,
    /// Oldest first; the queue trims it to [`PLAYED_CAP`] tracks overall.
    played: Vec<Played>,
    /// Every track this block has played that was not taken back by
    /// `previous`: unlike `played`, never trimmed.
    played_count: usize,
    /// The summed length of those tracks whose length is known.
    played_time: Duration,
    /// How many of them have no known length.
    played_unknown: usize,
}

impl Block {
    fn new(id: Uuid, owner: Requester, label: String, loading: bool, ordered: bool) -> Self {
        Self {
            id,
            owner,
            label,
            loading,
            ordered,
            played: Vec::new(),
            played_count: 0,
            played_time: Duration::ZERO,
            played_unknown: 0,
        }
    }

    /// Count a track as played.
    fn count_played(&mut self, entry: &QueueEntry) {
        self.played_count += 1;
        match entry.duration() {
            Some(d) => self.played_time += d,
            None => self.played_unknown += 1,
        }
    }

    /// Undo [`Self::count_played`] for a track taken back.
    fn uncount_played(&mut self, entry: &QueueEntry) {
        self.played_count = self.played_count.saturating_sub(1);
        match entry.duration() {
            Some(d) => self.played_time = self.played_time.saturating_sub(d),
            None => self.played_unknown = self.played_unknown.saturating_sub(1),
        }
    }
}

/// A skipped current entry that has left the list but whose `Ended` has not
/// come yet: where it will be recorded once it does.
struct Skipped {
    block: Uuid,
    link: PlayLink,
    /// Who skipped it; `None`: the bot.
    by: Option<UserId>,
}

/// What a place is held for: how the audit log names it, and what the queue
/// shows until the track is known.
#[derive(Debug, Clone)]
pub struct Held {
    pub label: String,
    pub meta: AuxMetadata,
    /// What was asked for, to look up again elsewhere. `None`: only the label
    /// is known.
    pub asked: Option<QueryType>,
}

/// A place known only by its label, such as a link or some words: the label is
/// its title, and nothing else about it is known.
impl From<String> for Held {
    fn from(label: String) -> Self {
        Self {
            meta: AuxMetadata {
                title: Some(label.clone()),
                ..AuxMetadata::default()
            },
            label,
            asked: None,
        }
    }
}

impl From<&str> for Held {
    fn from(label: &str) -> Self {
        Self::from(label.to_owned())
    }
}

struct Item {
    entry: QueueEntry,
    /// The block this track belongs to.
    block: Uuid,
    /// How to play it. `None`: a pending entry, a place held for a track
    /// still being resolved, which is never played or prepared.
    link: Option<PlayLink>,
    warm: Option<Warm>,
    /// When the place was taken, for a track that was pending first; see
    /// [`State::cold_start`].
    reserved_at: Option<tokio::time::Instant>,
    /// [`Held::asked`], while the entry is pending.
    asked: Option<QueryType>,
    /// Shared with the reservation of an entry that was pending.
    moved: Option<MovedMark>,
}

impl Item {
    fn ready(&self) -> bool {
        self.link.is_some()
    }

    /// A place held in `block` for a track still being resolved, shown as
    /// `held` says.
    fn pending(held: Held, block: Uuid, owner: Requester) -> Self {
        Self {
            entry: QueueEntry {
                pending: true,
                ..QueueEntry::new(Uuid::new_v4(), Some(held.meta), Some(owner))
            },
            block,
            link: None,
            warm: None,
            reserved_at: Some(tokio::time::Instant::now()),
            asked: held.asked,
            moved: Some(MovedMark::default()),
        }
    }
}

struct Watcher {
    kind: SignalKind,
    listener: Arc<dyn TrackListener>,
}

#[derive(Default)]
struct State {
    /// `[0]` is the current entry.
    entries: VecDeque<Item>,
    /// In the order they were made.
    blocks: Vec<Block>,
    /// Left the list, but the player has not yet said its `Ended`.
    departing: HashMap<Uuid, QueueEntry>,
    /// When each `departing` entry was stopped; see [`DEPARTING_GRACE`].
    stopped_at: HashMap<Uuid, tokio::time::Instant>,
    /// The departing entries that were skipped, which are kept as played
    /// when their `Ended` comes. 🪤 Their block must outlive the removal.
    skipped: HashMap<Uuid, Skipped>,
    /// The departing entries that left with their owner's queue.
    moved_away: HashSet<Uuid>,
    /// The ids of all played tracks, oldest first; bounded by [`PLAYED_CAP`].
    history: VecDeque<Uuid>,
    watchers: HashMap<Uuid, Vec<Watcher>>,
    listeners: Vec<Arc<dyn QueueListener>>,
    paused: bool,
    looping: bool,
    volume: Option<f32>,
    /// The entry the player was last told to play.
    playing: Option<Uuid>,
    /// The entry the player holds as next.
    prepared: Option<Uuid>,
    /// Times the entry in `playing`.
    clock: Option<Clock>,
    /// The mode in force: `chosen`, or linear while a game owns playback.
    mode: PlayMode,
    /// The mode the guild asked for.
    chosen: PlayMode,
    /// A `/gp` game owns playback: the queue plays linear until it ends.
    game: bool,
    /// Playback stopped while loading entries remained: the end of the
    /// queue is owed if they are all lost (see [`GuildQueue::owe_end`]).
    dry: bool,
    /// The queue has announced its end and nothing has played since: a late
    /// `Ended` of a stopped track, or a lost load, is not a second end.
    end_reported: bool,
    /// Makes shuffles repeat in tests.
    #[cfg(test)]
    shuffle_seed: Option<rand::rngs::StdRng>,
    /// A pause was asked for while nothing was current but entries were
    /// loading: the next entry to start is paused as it starts.
    hold: bool,
    /// How many [`Emptying`]s are held, and how many of them halt the list:
    /// while one does, no entry starts that was not playing already.
    emptying: usize,
    halted: usize,
    /// The play order as it was when the list began to be emptied, or was
    /// dropped. What leaves it one person after another is saved in this order:
    /// in `round_robin`, taking one person's songs can turn another's around.
    noted: Vec<Uuid>,
    /// Set once the bot has left and the list is kept only so that its songs
    /// can be saved. It is then frozen: the player is told nothing and heard
    /// no more, and a place is not given up.
    dropped: Option<Dropped>,
    /// The requesters with a turn, in the order each first had an item.
    turns: Vec<Requester>,
    /// The track the queue started while it was playing nothing, not yet
    /// playable: its id, when its wait began and from what. Its `Playable`
    /// records `cracktunes_first_audio_seconds`. A track that leaves before
    /// that hands its wait to the next one; a pause ends the wait unrecorded.
    cold_start: Option<(Uuid, tokio::time::Instant, crack_metrics::FirstAudioSince)>,
    /// When the queue last stopped into nothing playable, or when the wait
    /// began if nothing had been heard by then. A place taken while music
    /// played is timed from here, not from when it was taken.
    idle_since: Option<tokio::time::Instant>,
}

/// How a list came to be dropped, and whose songs were saved from it since.
#[derive(Debug, Clone)]
pub(crate) struct Dropped {
    /// Who made the bot leave.
    pub(crate) by: Actor,
    /// The channel it left.
    pub(crate) room: Option<ChannelId>,
    pub(crate) saved: HashSet<UserId>,
}

/// How long a stopped track's `Ended` is still expected. A player that never
/// delivers it (a dropped Lavalink connection mid-stop) must not hold the
/// end of the queue back for good: past this, the entry stays in `departing`
/// for its `Ended` lookup, but no longer counts as an end still due.
const DEPARTING_GRACE: Duration = Duration::from_secs(10);

impl State {
    /// Whether a stopped track's `Ended` is still due, within the grace.
    fn end_due(&self) -> bool {
        let now = tokio::time::Instant::now();
        self.departing.keys().any(|id| {
            self.stopped_at
                .get(id)
                .is_none_or(|at| now.saturating_duration_since(*at) < DEPARTING_GRACE)
        })
    }

    /// The owner of the lane `block` belongs to.
    fn owner_of(&self, block: Uuid) -> Requester {
        self.blocks
            .iter()
            .find(|b| b.id == block)
            .map_or(Requester::Auto, |b| b.owner)
    }

    /// Storage indices in play order; `[0]` is always `0`, the current entry.
    fn order(&self) -> Vec<usize> {
        if self.mode == PlayMode::Linear {
            return (0..self.entries.len()).collect();
        }
        let owners: Vec<Requester> = self
            .entries
            .iter()
            .map(|i| self.owner_of(i.block))
            .collect();
        play_order(&owners, &self.turns, self.mode)
    }

    /// Keep the play order, unless one is kept already.
    fn note_order(&mut self) {
        if self.noted.is_empty() {
            let order = self.order().into_iter();
            self.noted = order.map(|at| self.entries[at].entry.id).collect();
        }
    }

    /// The storage index a new block of `owner` goes in at play-order
    /// `index`: never ahead of the current entry. In `round_robin`, index 1
    /// is in front of the owner's own lane (the storage end if it has none).
    fn slot(&self, index: usize, owner: Requester) -> usize {
        let len = self.entries.len();
        if len == 0 {
            0
        } else if self.mode == PlayMode::RoundRobin && index <= 1 {
            (1..len)
                .find(|&at| self.owner_of(self.entries[at].block) == owner)
                .unwrap_or(len)
        } else if index >= len {
            len
        } else {
            self.order()[index.max(1)]
        }
    }

    /// The storage index of the entry that plays next: the first ready one
    /// of play order after the current entry. 🔑 A pending entry is never
    /// next while something ready waits behind it. 🔑 A block plays in its
    /// own order while it is `ordered` (a list nobody has shuffled or
    /// moved): a ready entry is not next while an entry of the same block
    /// that precedes it in storage order is still pending. Other blocks are
    /// unaffected.
    fn next_up(&self) -> Option<usize> {
        self.order().into_iter().skip(1).find(|&at| {
            let item = &self.entries[at];
            item.ready()
                && !(self.is_ordered(item.block)
                    && self
                        .entries
                        .iter()
                        .take(at)
                        .any(|before| before.block == item.block && !before.ready()))
        })
    }

    fn is_ordered(&self, block: Uuid) -> bool {
        self.blocks.iter().any(|b| b.id == block && b.ordered)
    }

    /// `block` no longer plays in list order.
    fn unorder(&mut self, block: Uuid) {
        if let Some(b) = self.blocks.iter_mut().find(|b| b.id == block) {
            b.ordered = false;
        }
    }

    /// With a pending entry in front, the first ready one of play order
    /// takes the front; the pending one stays first upcoming. 🔑 Nothing
    /// ready: the front stays pending and nothing plays.
    fn settle_front(&mut self) {
        if self.entries.front().is_none_or(Item::ready) {
            return;
        }
        if let Some(item) = self.next_up().and_then(|at| self.entries.remove(at)) {
            self.entries.push_front(item);
        }
    }

    /// Keep `turns` to the owners that have an item (the current entry's
    /// counts), adding the ones that gained one, in storage order, at the end.
    fn sync_turns(&mut self) {
        let owners: Vec<Requester> = self
            .entries
            .iter()
            .map(|i| self.owner_of(i.block))
            .collect();
        self.turns.retain(|t| owners.contains(t));
        for owner in owners {
            if !self.turns.contains(&owner) {
                self.turns.push(owner);
            }
        }
    }

    /// The current entry leaves the list, and the first of the play order
    /// (worked out before it left) takes storage `[0]`. 🔑 So the entry that
    /// is playing is always the front of the storage, whatever the mode.
    fn advance(&mut self) -> Option<Item> {
        let next = self.next_up();
        let gone = self.entries.pop_front()?;
        if let Some(item) = next.and_then(|n| self.entries.remove(n - 1)) {
            self.entries.push_front(item);
        }
        self.sync_turns();
        Some(gone)
    }
}

/// What the driver does to the player, in order.
enum Cmd {
    Play(PlayRequest),
    Prepare(PlayRequest),
    ForgetPrepared,
    Stop(Uuid),
    Pause,
    Resume,
    Volume(f32),
    Looping(bool),
    Barrier(oneshot::Sender<()>),
}

/// What the listener task announces, in order.
enum Announce {
    Ended(Box<TrackEnded>),
    RanDry,
    Signal(Uuid, TrackSignal),
    Barrier(oneshot::Sender<()>),
}

/// The answer of [`GuildQueue::owe_end`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owed {
    /// Only loading entries: the end is announced if they are lost.
    Marked,
    /// A ready entry is current.
    Playing,
    /// No entries.
    Empty,
}

/// Held while a list's songs are saved before it is emptied: see
/// [`GuildQueue::emptying`].
#[derive(Debug)]
pub(crate) struct Emptying {
    queue: Arc<GuildQueue>,
    halts: bool,
}

impl Drop for Emptying {
    fn drop(&mut self) {
        // A poisoned lock must not turn a drop into a second panic.
        let mut st = self
            .queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.halted = st.halted.saturating_sub(usize::from(self.halts));
        st.emptying = st.emptying.saturating_sub(1);
        // A dropped list keeps its order: it is saved from later.
        if st.emptying == 0 && st.dropped.is_none() {
            st.noted.clear();
        }
        self.queue.reconcile(&mut st, None);
    }
}

pub struct GuildQueue {
    guild: GuildId,
    state: Mutex<State>,
    player: Arc<dyn Player>,
    voice: Voice,
    cmds: mpsc::UnboundedSender<Cmd>,
    announce: mpsc::UnboundedSender<Announce>,
    /// Itself, for a task that may outlast the call that started it.
    me: Weak<GuildQueue>,
}

impl std::fmt::Debug for GuildQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuildQueue")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl GuildQueue {
    /// Spawns the driver and listener tasks; needs a tokio runtime.
    #[must_use]
    pub fn new(guild: GuildId, voice: Voice, factory: &PlayerFactory) -> Arc<Self> {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (cmds, cmd_rx) = mpsc::unbounded_channel();
        let (announce, announce_rx) = mpsc::unbounded_channel();
        let player = factory(guild, events_tx);
        let queue = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            guild,
            state: Mutex::new(State::default()),
            player: player.clone(),
            voice,
            cmds,
            announce,
        });
        tokio::spawn(drive(Arc::downgrade(&queue), player, cmd_rx, events_rx));
        tokio::spawn(listen(Arc::downgrade(&queue), announce_rx));
        queue
    }

    /// The guild this queue belongs to.
    #[must_use]
    pub fn guild(&self) -> GuildId {
        self.guild
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("queue state poisoned")
    }

    /// For a room whose songs are being saved before it is emptied: until what
    /// is returned is dropped, they are saved in the order they are in now.
    /// With `halts`, what plays plays on and nothing starts after it.
    pub(crate) fn emptying(self: &Arc<Self>, halts: bool) -> Emptying {
        let mut st = self.st();
        st.note_order();
        st.emptying += 1;
        st.halted += usize::from(halts);
        drop(st);
        Emptying {
            queue: self.clone(),
            halts,
        }
    }

    // ---- reads ----

    #[must_use]
    pub fn len(&self) -> usize {
        self.st().entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.st().entries.is_empty()
    }

    #[must_use]
    pub fn has_current(&self) -> bool {
        !self.is_empty()
    }

    #[must_use]
    pub fn current(&self) -> Option<QueueEntry> {
        self.st().entries.front().map(|i| i.entry.clone())
    }

    /// In play order; `[0]` is the current entry.
    #[must_use]
    pub fn entries(&self) -> Vec<QueueEntry> {
        let st = self.st();
        st.order()
            .into_iter()
            .map(|at| st.entries[at].entry.clone())
            .collect()
    }

    /// Every block, in the play order of its first remaining item; blocks with
    /// none come last, oldest first.
    #[must_use]
    pub fn blocks(&self) -> Vec<BlockView> {
        let st = self.st();
        let mut rank = vec![0; st.entries.len()];
        for (play, storage) in st.order().into_iter().enumerate() {
            rank[storage] = play;
        }
        let mut views: Vec<(usize, BlockView)> = st
            .blocks
            .iter()
            .map(|b| {
                let remaining: Vec<Uuid> = st
                    .entries
                    .iter()
                    .filter(|i| i.block == b.id)
                    .map(|i| i.entry.id)
                    .collect();
                let first = (0..st.entries.len())
                    .filter(|&at| st.entries[at].block == b.id)
                    .map(|at| rank[at])
                    .min()
                    .unwrap_or(usize::MAX);
                let view = BlockView {
                    id: b.id,
                    owner: b.owner,
                    label: b.label.clone(),
                    loading: b.loading,
                    played: b.played.iter().map(|p| p.entry.clone()).collect(),
                    played_count: b.played_count,
                    played_time: b.played_time,
                    played_unknown: b.played_unknown,
                    remaining,
                };
                (first, view)
            })
            .collect();
        views.sort_by_key(|(first, _)| *first);
        views.into_iter().map(|(_, view)| view).collect()
    }

    /// The block `entry` belongs to; `None` if it is not in the list.
    #[must_use]
    pub fn block_of(&self, entry: Uuid) -> Option<Uuid> {
        self.st()
            .entries
            .iter()
            .find(|i| i.entry.id == entry)
            .map(|i| i.block)
    }

    #[must_use]
    pub fn mode(&self) -> PlayMode {
        self.st().mode
    }

    /// Every entry in storage order, `[0]` the current one. Only tests need
    /// it: nothing saves or shows storage order.
    #[cfg(test)]
    #[must_use]
    pub fn stored(&self) -> Vec<QueueEntry> {
        self.st().entries.iter().map(|i| i.entry.clone()).collect()
    }

    #[must_use]
    pub fn paused(&self) -> bool {
        self.st().paused
    }

    #[must_use]
    pub fn looping(&self) -> bool {
        self.st().looping
    }

    pub async fn view(&self) -> QueueView {
        let entries = self.entries();
        let channel = self.voice.channel().await;
        QueueView { channel, entries }
    }

    /// The current entry's playback; `None` when nothing is current or the
    /// player does not answer.
    pub async fn playback(&self) -> Option<Playback> {
        let (id, paused, looping) = self.current_flags()?;
        self.playback_of_flags(id, paused, looping).await
    }

    /// `None` unless `id` is the current entry.
    pub async fn playback_of(&self, id: Uuid) -> Option<Playback> {
        let (current, paused, looping) = self.current_flags()?;
        if current != id {
            return None;
        }
        self.playback_of_flags(id, paused, looping).await
    }

    pub async fn view_and_playback(&self) -> (QueueView, Option<Playback>) {
        let view = self.view().await;
        let playback = match view.current() {
            Some(current) => self.playback_of(current.id).await,
            None => None,
        };
        (view, playback)
    }

    pub async fn current_and_playback(&self) -> Option<(QueueEntry, Option<Playback>)> {
        let current = self.current()?;
        let playback = self.playback_of(current.id).await;
        Some((current, playback))
    }

    /// The player's progress of the current entry.
    pub async fn progress(&self) -> Option<Progress> {
        let id = self.current()?.id;
        self.progress_of(id).await
    }

    fn current_flags(&self) -> Option<(Uuid, bool, bool)> {
        let st = self.st();
        st.entries
            .front()
            .filter(|i| i.ready())
            .map(|i| (i.entry.id, st.paused, st.looping))
    }

    async fn progress_of(&self, id: Uuid) -> Option<Progress> {
        tokio::time::timeout(TRACK_INFO_TIMEOUT, self.player.progress(id))
            .await
            .ok()
            .flatten()
    }

    async fn playback_of_flags(&self, id: Uuid, paused: bool, looping: bool) -> Option<Playback> {
        let progress = self.progress_of(id).await?;
        Some(Playback {
            position: self.believed(id, progress.position),
            play_time: progress.play_time,
            playing: !paused,
            paused,
            looping,
        })
    }

    /// Where the current entry `id` is, the player saying `said`: the clock's
    /// place until the player has got to where the song was to start.
    fn believed(&self, id: Uuid, said: Duration) -> Duration {
        let mut st = self.st();
        let looping = st.looping;
        let Some(clock) = st.clock.as_mut().filter(|c| c.id == id) else {
            return said;
        };
        if clock.place.is_some_and(|place| said < place) {
            return clock.position(looping);
        }
        clock.place = None;
        said
    }

    /// The current entry and how far into its song it is, by the queue's own
    /// clock: the player is not asked.
    #[must_use]
    pub fn position(&self) -> Option<(Uuid, Duration)> {
        let st = self.st();
        let clock = st.clock.as_ref().filter(|c| st.playing == Some(c.id))?;
        Some((clock.id, clock.position(st.looping)))
    }

    // ---- listeners ----

    pub fn add_listener(&self, listener: Arc<dyn QueueListener>) {
        self.st().listeners.push(listener);
    }

    pub fn clear_listeners(&self) {
        self.st().listeners.clear();
    }

    /// Everything sent so far has been acted on: commands by the player,
    /// events by the queue, announcements by the listeners.
    ///
    /// 🪤 Never call this from a listener callback: callbacks run on the
    /// listener task, so it would wait on itself.
    pub async fn settled(&self) {
        // An event the driver handles can make a command and an
        // announcement, and a command can make an event; three passes reach
        // the end of every chain the player and queue produce.
        for _ in 0..3 {
            let (tx, rx) = oneshot::channel();
            if self.cmds.send(Cmd::Barrier(tx)).is_err() || rx.await.is_err() {
                return;
            }
            let (tx, rx) = oneshot::channel();
            if self.announce.send(Announce::Barrier(tx)).is_err() || rx.await.is_err() {
                return;
            }
        }
    }

    // ---- changes ----

    /// Queue `new` at the back as one new block; the block's id and the
    /// entries added.
    pub(crate) fn push_back(&self, block: NewBlock, new: Vec<NewEntry>) -> (Uuid, Vec<QueueEntry>) {
        let mut st = self.st();
        let len = st.entries.len();
        self.insert_new_block(&mut st, len, block, new)
    }

    /// Queue `new` at play-order `index` (never ahead of the current entry)
    /// as one new block; the block's id and the entries added. In
    /// `round_robin`, index 1 is the front of the owner's own lane.
    pub(crate) fn insert_at(
        &self,
        index: usize,
        block: NewBlock,
        new: Vec<NewEntry>,
    ) -> (Uuid, Vec<QueueEntry>) {
        let mut st = self.st();
        let at = st.slot(index, block.owner);
        self.insert_new_block(&mut st, at, block, new)
    }

    /// [`reserve_on`](Self::reserve_on) for `owner`'s own song.
    #[cfg(test)]
    pub(crate) fn reserve(
        self: &Arc<Self>,
        owner: Requester,
        held: Held,
        at: Place,
    ) -> Reservation {
        self.reserve_on(&Turn::resumed(owner, Standing::Own), held, at)
    }

    /// [`reserve_many_on`](Self::reserve_many_on) for `owner`'s own songs.
    #[cfg(test)]
    pub(crate) fn reserve_many(
        self: &Arc<Self>,
        owner: Requester,
        label: String,
        held: Vec<Held>,
        at: Place,
    ) -> Vec<Reservation> {
        let turn = Turn::resumed(owner, Standing::Own);
        self.reserve_many_on(&turn, label, held, at)
    }

    /// Hold a place for a track still being resolved: a new block of its own
    /// owned by `turn`'s owner, labelled as `held` is, with one pending entry at the
    /// back or in the `Next` slot. The block is not `loading` (the spec's
    /// draft said it was): a one-track block has nothing more to load, and a
    /// loading flag would keep the block alive after the entry is removed or
    /// failed. The place is given up when the
    /// reservation is dropped without a fill.
    pub(crate) fn reserve_on(self: &Arc<Self>, turn: &Turn, held: Held, at: Place) -> Reservation {
        let owner = turn.owner();
        let mut st = self.st();
        let index = match at {
            Place::Back => st.entries.len(),
            Place::Next => 1,
        };
        let slot = st.slot(index, owner);
        let block = Uuid::new_v4();
        let label = held.label.clone();
        let mut item = Item::pending(held, block, owner);
        turn.stamp(&mut item.entry);
        let id = item.entry.id;
        let moved = item.moved.clone().unwrap_or_default();
        st.blocks
            .push(Block::new(block, owner, label, false, false));
        st.entries.insert(slot, item);
        st.sync_turns();
        self.reconcile(&mut st, None);
        drop(st);
        Reservation {
            queue: self.clone(),
            id,
            block,
            at,
            moved,
        }
    }

    /// Hold a place for every track of a list still being resolved: one new
    /// block labelled `label` owned by `turn`'s owner, with one pending entry per
    /// element of `held` (shown as it says), together and in order: at the
    /// back, or where [`reserve_on`](Self::reserve_on) puts a `Next` place. Every
    /// reservation is at `at`, in the same block; each gives its place up
    /// when dropped without a fill. `held` empty: nothing is reserved and
    /// no block is made.
    pub(crate) fn reserve_many_on(
        self: &Arc<Self>,
        turn: &Turn,
        label: String,
        held: Vec<Held>,
        at: Place,
    ) -> Vec<Reservation> {
        if held.is_empty() {
            return Vec::new();
        }
        let owner = turn.owner();
        let mut st = self.st();
        let index = match at {
            Place::Back => st.entries.len(),
            Place::Next => 1,
        };
        let slot = st.slot(index, owner);
        let block = Uuid::new_v4();
        st.blocks.push(Block::new(block, owner, label, false, true));
        let mut places = Vec::with_capacity(held.len());
        for (offset, held) in held.into_iter().enumerate() {
            let mut item = Item::pending(held, block, owner);
            turn.stamp(&mut item.entry);
            places.push((item.entry.id, item.moved.clone().unwrap_or_default()));
            st.entries.insert(slot + offset, item);
        }
        st.sync_turns();
        self.reconcile(&mut st, None);
        drop(st);
        places
            .into_iter()
            .map(|(id, moved)| Reservation {
                queue: self.clone(),
                id,
                block,
                at,
                moved,
            })
            .collect()
    }

    /// Whether the entry `id` is in the queue and still waiting for its
    /// track.
    #[must_use]
    pub fn is_pending(&self, id: Uuid) -> bool {
        self.st()
            .entries
            .iter()
            .any(|i| i.entry.id == id && !i.ready())
    }

    /// The entries still waiting for their track, in the order they will play,
    /// each with its place in that order (0 is the front).
    #[must_use]
    pub fn pending(&self) -> Vec<(usize, Uuid)> {
        let st = self.st();
        st.order()
            .into_iter()
            .enumerate()
            .filter(|(_, at)| !st.entries[*at].ready())
            .map(|(place, at)| (place, st.entries[at].entry.id))
            .collect()
    }

    /// Turn the pending entry `id` into `new`, keeping its id, place,
    /// standing and requester.
    /// The entry as the queue now holds it. `None`: there is no such pending
    /// entry (it was removed, or already filled), and nothing is added.
    pub(crate) fn fill(&self, id: Uuid, new: NewEntry) -> Option<QueueEntry> {
        let mut st = self.st();
        let item = st
            .entries
            .iter_mut()
            .find(|i| i.entry.id == id && !i.ready())?;
        // What was found may be too short to hold the place.
        let start_at = item
            .entry
            .start_at
            .or(new.entry.start_at)
            .filter(|at| new.entry.duration().is_none_or(|length| *at < length));
        item.entry = QueueEntry {
            id,
            standing: item.entry.standing,
            requester: item.entry.requester,
            start_at,
            ..new.entry
        };
        item.asked = None;
        item.moved = None;
        item.link = Some(new.source.link);
        item.warm = new.source.warm;
        let entry = item.entry.clone();
        self.reconcile(&mut st, None);
        Some(entry)
    }

    #[cfg(test)]
    pub(crate) fn seed_shuffles(&self, seed: u64) {
        use rand::SeedableRng;
        self.st().shuffle_seed = Some(rand::rngs::StdRng::seed_from_u64(seed));
    }

    #[cfg(test)]
    pub(crate) fn set_standing(&self, id: Uuid, standing: crate::music::view::Standing) {
        let mut st = self.st();
        if let Some(item) = st.entries.iter_mut().find(|i| i.entry.id == id) {
            item.entry.standing = standing;
        }
    }

    /// Give up the pending entry `id`. Losing the last loading entry after
    /// playback stopped into it announces [`Announce::RanDry`]. `false`:
    /// there is no such pending entry.
    pub(crate) fn fail(&self, id: Uuid) -> bool {
        let mut st = self.st();
        self.fail_in(&mut st, id)
    }

    fn fail_in(&self, st: &mut State, id: Uuid) -> bool {
        // A place in a dropped list is still to be saved, as what was asked.
        if st.dropped.is_some() {
            return false;
        }
        let Some(at) = st
            .entries
            .iter()
            .position(|i| i.entry.id == id && !i.ready())
        else {
            return false;
        };
        let taken = self.take_out(st, at, false);
        self.reconcile(st, None);
        taken.is_some()
    }

    /// Add `new` to `block`, directly after its last remaining item, so a
    /// later insert never lands in the middle of it. With none left it goes
    /// to the end. An unknown block gets a new block at the end: tracks are
    /// never dropped.
    pub(crate) fn append_to(&self, block: Uuid, new: Vec<NewEntry>) -> Vec<QueueEntry> {
        let mut st = self.st();
        if !st.blocks.iter().any(|b| b.id == block) {
            let len = st.entries.len();
            let description = NewBlock::of(&new);
            return self.insert_new_block(&mut st, len, description, new).1;
        }
        let index = st
            .entries
            .iter()
            .rposition(|i| i.block == block)
            .map_or(st.entries.len(), |last| last + 1);
        self.insert_locked(&mut st, index, block, new)
    }

    /// Add `new` to `block` at the very end of the list, wherever the block's
    /// other items are: unlike [`append_to`](Self::append_to) it moves
    /// nothing, so a list rebuilt item by item keeps its order. An unknown
    /// block gets a new block at the end: tracks are never dropped.
    pub(crate) fn push_back_into(&self, block: Uuid, new: Vec<NewEntry>) -> Vec<QueueEntry> {
        let mut st = self.st();
        let len = st.entries.len();
        if st.blocks.iter().any(|b| b.id == block) {
            self.insert_locked(&mut st, len, block, new)
        } else {
            let description = NewBlock::of(&new);
            self.insert_new_block(&mut st, len, description, new).1
        }
    }

    /// The block takes no more tracks.
    pub(crate) fn finish_block(&self, block: Uuid) {
        // Called from a drop: a poisoned lock must not become a second panic.
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(b) = st.blocks.iter_mut().find(|b| b.id == block) {
            b.loading = false;
        }
        self.forget_if_done(&mut st, block);
    }

    fn insert_new_block(
        &self,
        st: &mut State,
        index: usize,
        block: NewBlock,
        new: Vec<NewEntry>,
    ) -> (Uuid, Vec<QueueEntry>) {
        let id = Uuid::new_v4();
        st.blocks.push(Block::new(
            id,
            block.owner,
            block.label,
            block.loading,
            false,
        ));
        let added = self.insert_locked(st, index, id, new);
        (id, added)
    }

    fn insert_locked(
        &self,
        st: &mut State,
        index: usize,
        block: Uuid,
        new: Vec<NewEntry>,
    ) -> Vec<QueueEntry> {
        let added: Vec<QueueEntry> = new.iter().map(|n| n.entry.clone()).collect();
        for (offset, n) in new.into_iter().enumerate() {
            st.entries.insert(
                index + offset,
                Item {
                    entry: n.entry,
                    block,
                    link: Some(n.source.link),
                    warm: n.source.warm,
                    reserved_at: None,
                    asked: None,
                    moved: None,
                },
            );
        }
        // An empty insert into a block that is not loading leaves nothing.
        self.forget_if_done(st, block);
        st.sync_turns();
        self.reconcile(st, None);
        added
    }

    /// Drop `block` when nothing can come of it: not loading, no item left,
    /// no skipped entry still to be recorded, and nothing played.
    fn forget_if_done(&self, st: &mut State, block: Uuid) {
        let held = st.entries.iter().any(|i| i.block == block)
            || st.skipped.values().any(|s| s.block == block);
        st.blocks
            .retain(|b| b.id != block || b.loading || held || !b.played.is_empty());
    }

    /// Keep `entry` as played by its block, forgetting the oldest played
    /// track of the queue if there are too many. A block that is gone keeps
    /// nothing.
    fn record_played(&self, st: &mut State, block: Uuid, entry: QueueEntry, link: PlayLink) {
        // A `/gp` game's clips are not music the guild played.
        if st.game {
            return;
        }
        let Some(b) = st.blocks.iter_mut().find(|b| b.id == block) else {
            return;
        };
        st.history.push_back(entry.id);
        b.count_played(&entry);
        b.played.push(Played { entry, link });
        while st.history.len() > PLAYED_CAP {
            let Some(oldest) = st.history.pop_front() else {
                break;
            };
            let owner = st
                .blocks
                .iter_mut()
                .find(|b| b.played.iter().any(|p| p.entry.id == oldest));
            if let Some(owner) = owner {
                owner.played.retain(|p| p.entry.id != oldest);
                let id = owner.id;
                self.forget_if_done(st, id);
            }
        }
    }

    /// Called when an end recorded [`Left::Nothing`] but the queue has
    /// entries by now. Only loading entries: the end of the queue is owed if
    /// they are lost (`Marked`). A ready current: it is playing. No entries:
    /// the queue is empty.
    pub fn owe_end(&self) -> Owed {
        let mut st = self.st();
        if st.entries.is_empty() {
            Owed::Empty
        } else if st.playing.is_some() {
            Owed::Playing
        } else {
            st.dry = true;
            // The end is deferred to the loading entries.
            st.end_reported = false;
            Owed::Marked
        }
    }

    /// What the queue holds now.
    fn left(st: &State) -> Left {
        if st.entries.is_empty() {
            if st.end_due() {
                Left::Departing
            } else {
                Left::Nothing
            }
        } else if st.playing.is_some() {
            Left::Ready
        } else if st.halted > 0 {
            // The room is being emptied: what is left is neither announced as
            // next nor as the end.
            Left::Departing
        } else {
            Left::Loading
        }
    }

    /// The track the queue played most recently, if any is still remembered.
    #[must_use]
    pub fn last_played(&self) -> Option<QueueEntry> {
        let st = self.st();
        let id = *st.history.back()?;
        st.blocks
            .iter()
            .flat_map(|b| b.played.iter())
            .find(|p| p.entry.id == id)
            .map(|p| p.entry.clone())
    }

    /// Bring back the track its block last played, as the current entry.
    /// With no history in the current entry's block, the queue's most
    /// recently played track comes back instead. The old current entry stays
    /// in the list, next in line; it is stopped and will play again.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the first caller is a later task")
    )]
    pub(crate) fn previous(&self) -> Option<QueueEntry> {
        let mut st = self.st();
        let own = st
            .entries
            .front()
            .and_then(|i| st.blocks.iter().find(|b| b.id == i.block))
            .and_then(|b| b.played.last().map(|p| (b.id, p.entry.id)));
        let (block, id) = own.or_else(|| {
            let id = *st.history.back()?;
            let b = st
                .blocks
                .iter()
                .find(|b| b.played.iter().any(|p| p.entry.id == id))?;
            Some((b.id, id))
        })?;
        let b = st.blocks.iter_mut().find(|b| b.id == block)?;
        let at = b.played.iter().position(|p| p.entry.id == id)?;
        let played = b.played.remove(at);
        b.uncount_played(&played.entry);
        st.history.retain(|h| *h != id);
        // A pending front was never playing: nothing to stop.
        let stop = st.entries.front().filter(|i| i.ready()).map(|i| i.entry.id);
        let entry = played.entry.clone();
        st.entries.push_front(Item {
            entry: played.entry,
            block,
            link: Some(played.link),
            warm: None,
            reserved_at: None,
            asked: None,
            moved: None,
        });
        st.sync_turns();
        self.reconcile(&mut st, stop);
        Some(entry)
    }

    pub(crate) fn remove_at(&self, index: usize) -> Option<QueueEntry> {
        let mut st = self.st();
        let at = *st.order().get(index)?;
        let (entry, stop) = self.take_out(&mut st, at, false)?;
        self.reconcile(&mut st, stop);
        Some(entry)
    }

    /// The entry and the play-order index it had.
    pub(crate) fn remove_by_id(&self, id: Uuid) -> Option<(QueueEntry, usize)> {
        let mut st = self.st();
        let at = st.entries.iter().position(|i| i.entry.id == id)?;
        let index = st.order().iter().position(|&s| s == at)?;
        let (entry, stop) = self.take_out(&mut st, at, false)?;
        self.reconcile(&mut st, stop);
        Some((entry, index))
    }

    /// Take storage `index` out of the list. The current entry departs (and must be
    /// stopped); an upcoming one is forgotten. No reconcile.
    ///
    /// 🪤 `skipped` marks a departing entry to be kept as played when it
    /// ends; the block is kept for it, since the removal may be the block's
    /// last item.
    fn take_out(
        &self,
        st: &mut State,
        index: usize,
        skipped: bool,
    ) -> Option<(QueueEntry, Option<Uuid>)> {
        self.take_out_with(st, index, skipped, true)
    }

    /// [`Self::take_out`]; with `sync` false the caller syncs the turns once
    /// after a bulk removal (and before taking the front, which reads them).
    fn take_out_with(
        &self,
        st: &mut State,
        index: usize,
        skipped: bool,
        sync: bool,
    ) -> Option<(QueueEntry, Option<Uuid>)> {
        let item = if index == 0 {
            st.advance()?
        } else {
            let item = st.entries.remove(index)?;
            if sync {
                st.sync_turns();
            }
            item
        };
        let entry = item.entry.clone();
        // 🪤 A pending entry never played, nor did a front held back by a
        // `Halt`: nothing to stop, nothing to wait for, nothing to record or
        // announce.
        let playing = index == 0 && st.playing == Some(entry.id);
        if let (true, true, Some(link)) = (playing, skipped, item.link) {
            st.skipped.insert(
                entry.id,
                Skipped {
                    block: item.block,
                    link,
                    by: None,
                },
            );
        }
        self.forget_if_done(st, item.block);
        if playing {
            st.departing.insert(entry.id, entry.clone());
            st.stopped_at.insert(entry.id, tokio::time::Instant::now());
            Some((entry.clone(), Some(entry.id)))
        } else {
            st.watchers.remove(&entry.id);
            Some((entry, None))
        }
    }

    /// Move the entry at play-order `at` so it ends at play-order `to`, and
    /// into the block it lands in: the one of the entry it goes in front of
    /// (the last entry, when moved to the end).
    pub(crate) fn move_entry(&self, at: usize, to: usize) -> Option<QueueEntry> {
        let mut st = self.st();
        // The current entry neither moves nor is moved over.
        let (at, to) = (at.max(1), to.max(1));
        let from = *st.order().get(at)?;
        let mut item = st.entries.remove(from)?;
        let entry = item.entry.clone();
        let old_block = item.block;
        // The list without the item: `to` is the entry it goes in front of.
        let order = st.order();
        let (target, place) = if to < order.len() {
            (order[to], order[to])
        } else {
            let last = *order.last()?;
            (last, last + 1)
        };
        item.block = st.entries[target].block;
        // Out of one block and into another (or within one).
        st.unorder(old_block);
        st.unorder(item.block);
        st.entries.insert(place, item);
        self.forget_if_done(&mut st, old_block);
        st.sync_turns();
        self.reconcile(&mut st, None);
        Some(entry)
    }

    /// Remove play-order `range` (clamped); returns how many were removed.
    pub(crate) fn drain(&self, range: Range<usize>) -> usize {
        self.drain_if(range, |_| true)
    }

    /// [`Self::drain`], of those `doomed` says.
    pub(crate) fn drain_if(
        &self,
        range: Range<usize>,
        doomed: impl Fn(&QueueEntry) -> bool,
    ) -> usize {
        let mut st = self.st();
        let len = st.entries.len();
        let (start, end) = (range.start.min(len), range.end.min(len));
        if start >= end {
            return 0;
        }
        // Latest first, so the current entry goes last.
        let order = st.order();
        let doomed: Vec<Uuid> = order[start..end]
            .iter()
            .map(|&at| &st.entries[at].entry)
            .filter(|entry| doomed(entry))
            .map(|entry| entry.id)
            .collect();
        let mut stop = None;
        for id in doomed.iter().rev() {
            let Some(at) = st.entries.iter().position(|i| i.entry.id == *id) else {
                continue;
            };
            if at == 0 {
                st.sync_turns();
            }
            if let Some((_, s)) = self.take_out_with(&mut st, at, false, false) {
                stop = stop.or(s);
            }
        }
        st.sync_turns();
        self.reconcile(&mut st, stop);
        doomed.len()
    }

    /// Returns how many were reordered; fewer than two changes nothing.
    /// `linear` shuffles every upcoming entry; `round_robin` shuffles inside
    /// each block (a block with one upcoming entry has nothing to shuffle).
    /// An entry of a locked image keeps its place, and the others are
    /// shuffled around it.
    pub(crate) fn shuffle_upcoming(&self) -> usize {
        let mut st = self.st();
        let free: Vec<(usize, Uuid)> = st
            .entries
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, item)| item.entry.standing != (Standing::Image { locked: true }))
            .map(|(at, item)| (at, item.block))
            .collect();
        // The storage slots that trade places with each other.
        let groups: Vec<Vec<usize>> = match st.mode {
            PlayMode::Linear => vec![free.iter().map(|(at, _)| *at).collect()],
            PlayMode::RoundRobin => {
                let mut blocks: Vec<(Uuid, Vec<usize>)> = Vec::new();
                for &(at, block) in &free {
                    match blocks.iter_mut().find(|(b, _)| *b == block) {
                        Some((_, held)) => held.push(at),
                        None => blocks.push((block, vec![at])),
                    }
                }
                blocks.into_iter().map(|(_, held)| held).collect()
            },
        };
        let mut shuffled = 0;
        #[cfg(not(test))]
        let mut rng = rand::rng();
        #[cfg(test)]
        let mut rng = st.shuffle_seed.take().unwrap_or_else(|| {
            use rand::SeedableRng;
            rand::rngs::StdRng::seed_from_u64(rand::random())
        });
        for held in groups.iter().filter(|held| held.len() >= 2) {
            for &at in held {
                let block = st.entries[at].block;
                st.unorder(block);
            }
            fisher_yates_swaps(held.len(), &mut rng, |a, b| {
                st.entries.swap(held[a], held[b]);
            });
            shuffled += held.len();
        }
        #[cfg(test)]
        {
            st.shuffle_seed = Some(rng);
        }
        if shuffled == 0 {
            return 0;
        }
        self.reconcile(&mut st, None);
        shuffled
    }

    /// The current entry departs and, when it ends, is kept as played.
    /// `None`: nothing is playing. 🔑 A pending front is not playing, so it
    /// is left in place: a skip never takes away a place that was only held.
    /// `by`: who skipped it, when a person did.
    pub(crate) fn skip_current(&self, by: Option<UserId>) -> Option<QueueEntry> {
        let mut st = self.st();
        if !st.entries.front().is_some_and(Item::ready) {
            return None;
        }
        let (entry, stop) = self.take_out(&mut st, 0, true)?;
        if let Some(skipped) = st.skipped.get_mut(&entry.id) {
            skipped.by = by;
        }
        self.reconcile(&mut st, stop);
        Some(entry)
    }

    /// Empty the queue; returns how many were queued.
    pub(crate) fn stop_all(&self) -> usize {
        self.stop_if(|_| true)
    }

    /// Remove the entries `doomed` says, wherever they are; returns how many.
    pub(crate) fn stop_if(&self, doomed: impl Fn(&QueueEntry) -> bool) -> usize {
        let mut st = self.st();
        let len = st.entries.len();
        let mut stop = None;
        let mut removed = 0;
        for index in (0..len).rev() {
            if !doomed(&st.entries[index].entry) {
                continue;
            }
            removed += 1;
            if index == 0 {
                st.sync_turns();
            }
            if let Some((_, s)) = self.take_out_with(&mut st, index, false, false) {
                stop = stop.or(s);
            }
        }
        st.sync_turns();
        st.dry = false;
        st.hold = false;
        self.reconcile(&mut st, stop);
        removed
    }

    /// Play in `mode` from now on (once any game is over, when one owns
    /// playback). Storage is never reordered; the entry that plays next is
    /// chosen again. Outside `music::ops`, use `ops::set_mode`.
    pub(crate) fn set_mode(&self, mode: PlayMode) {
        let mut st = self.st();
        st.chosen = mode;
        st.mode = if st.game { PlayMode::Linear } else { mode };
        self.reconcile(&mut st, None);
    }

    /// A game starts or stops owning playback: linear while it does, the
    /// guild's chosen mode again the moment it stops.
    pub(crate) fn set_game(&self, game: bool) {
        let mut st = self.st();
        if st.game == game {
            return;
        }
        st.game = game;
        st.mode = if game { PlayMode::Linear } else { st.chosen };
        self.reconcile(&mut st, None);
    }

    /// `false`: nothing is current and nothing is queued. With only loading
    /// entries, the pause is armed (`hold`) and applied as one starts.
    pub(crate) fn set_paused(&self, paused: bool) -> bool {
        let mut st = self.st();
        if st.playing.is_none() {
            if st.entries.is_empty() {
                return false;
            }
            st.hold = paused;
            return true;
        }
        if st.paused != paused {
            st.paused = paused;
            let (looping, frozen) = (st.looping, st.dropped.is_some());
            if let Some(clock) = &mut st.clock {
                if paused {
                    clock.stop(looping);
                } else if clock.playable && !frozen {
                    clock.run();
                }
            }
            if paused {
                // Songbird may not ready a paused track until it is resumed.
                st.cold_start = None;
            }
            self.send(if paused { Cmd::Pause } else { Cmd::Resume });
        }
        true
    }

    /// `false`: nothing is current.
    pub(crate) fn set_looping(&self, on: bool) -> bool {
        let mut st = self.st();
        if st.playing.is_none() {
            return false;
        }
        if st.looping != on {
            // Fold the time run so far the old way.
            let looping = st.looping;
            if let Some(clock) = &mut st.clock {
                let position = clock.position(looping);
                clock.set(position);
            }
            st.looping = on;
            self.send(Cmd::Looping(on));
        }
        true
    }

    pub(crate) fn set_volume(&self, volume: f32) {
        let mut st = self.st();
        st.volume = Some(volume);
        self.send(Cmd::Volume(volume));
    }

    /// Seek the current entry `id`. Waits for the commands already sent (a
    /// `Play` just queued has reached the player), not for listeners, so it
    /// may be called from inside a listener callback.
    pub(crate) async fn seek(
        &self,
        id: Uuid,
        to: Duration,
        limit: Option<Duration>,
    ) -> SeekOutcome {
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.st();
            if st
                .entries
                .front()
                .is_none_or(|i| i.entry.id != id || !i.ready())
            {
                return SeekOutcome::Failed;
            }
            // Past its start, a seek that fails is the asker's, not the
            // start's.
            if let Some(clock) = st.clock.as_mut().filter(|c| c.playable) {
                clock.starting = false;
            }
            self.send(Cmd::Barrier(tx));
        }
        // 🔑 The barrier wait is inside the limit: a hung player stalls the
        // driver, and so the barrier, and the caller's limit must still hold.
        let run = async {
            if rx.await.is_err() {
                return SeekOutcome::Failed;
            }
            // Its own task: a seek that confirms after `limit` still moves
            // the clock.
            let (player, queue) = (self.player.clone(), self.me.clone());
            let seek = tokio::spawn(async move {
                match player.seek(id, to).await {
                    Ok(()) => {
                        if let Some(queue) = queue.upgrade() {
                            queue.sought(id, to);
                        }
                        SeekOutcome::Done
                    },
                    Err(error) => {
                        tracing::warn!(%id, %error, "the player could not seek");
                        SeekOutcome::Failed
                    },
                }
            });
            seek.await.unwrap_or_else(|error| {
                tracing::warn!(%id, %error, "the seek did not finish");
                SeekOutcome::Failed
            })
        };
        match limit {
            Some(limit) => tokio::time::timeout(limit, run)
                .await
                .unwrap_or(SeekOutcome::TimedOut),
            None => run.await,
        }
    }

    /// The player moved `id` to `to`.
    fn sought(&self, id: Uuid, to: Duration) {
        let mut st = self.st();
        if st.dropped.is_some() || st.playing != Some(id) {
            return;
        }
        if let Some(clock) = st.clock.as_mut().filter(|c| c.id == id) {
            clock.set(to);
            clock.place = None;
        }
    }

    /// # Errors
    /// `id` is not current, upcoming or departing.
    pub(crate) fn watch(
        &self,
        id: Uuid,
        on: &[SignalKind],
        l: Arc<dyn TrackListener>,
    ) -> Result<(), TrackGone> {
        let mut st = self.st();
        if !st.departing.contains_key(&id) && !st.entries.iter().any(|i| i.entry.id == id) {
            return Err(TrackGone(format!("{id} is not in the queue")));
        }
        let list = st.watchers.entry(id).or_default();
        for &kind in on {
            list.push(Watcher {
                kind,
                listener: l.clone(),
            });
        }
        Ok(())
    }

    /// The current entry departs (as a skip, unaudited); an upcoming one is
    /// removed and nothing is announced.
    ///
    /// # Errors
    /// `id` is not current or upcoming.
    pub(crate) fn stop_entry(&self, id: Uuid) -> Result<(), TrackGone> {
        self.remove_by_id(id)
            .map(|_| ())
            .ok_or_else(|| TrackGone(format!("{id} is not in the queue")))
    }

    // ---- the one place commands are made ----

    fn send(&self, cmd: Cmd) {
        // The driver ends only when the queue is dropped; nothing to tell.
        let _ = self.cmds.send(cmd);
    }

    /// What the player is told to play; `None` for a pending entry.
    fn request(id: Uuid, item: &mut Item, volume: Option<f32>) -> Option<PlayRequest> {
        Some(PlayRequest {
            id,
            link: item.link.clone()?,
            warm: item.warm.take(),
            volume,
            preload_at: preload_from_metadata(item.entry.meta.as_ref()),
            start_at: item.entry.start_at,
        })
    }

    /// Bring the player in line with the list, in this order: `Stop(old
    /// current)` if `stop`; `Play(new current)`; `ForgetPrepared`;
    /// `Prepare(play-order [1])`.
    fn reconcile(&self, st: &mut State, stop: Option<Uuid>) {
        if st.dropped.is_some() {
            return;
        }
        if let Some(old) = stop {
            self.send(Cmd::Stop(old));
        }
        st.settle_front();
        let volume = st.volume;
        // 🔑 A pending front is not playing: nothing is current until a
        // ready entry is.
        let mut current = st.entries.front().filter(|i| i.ready()).map(|i| i.entry.id);
        // 🔑 Halted, a ready front that was not playing stays unstarted.
        if st.halted > 0 && current != st.playing {
            current = None;
        }
        if current != st.playing {
            let stopped = st.playing.is_some() && current.is_none();
            let was_idle = st.playing.is_none();
            // Still set only if the track leaving was never playable.
            let unheard = st.cold_start.take();
            st.cold_start = match (current, st.entries.front()) {
                (Some(id), Some(front)) if was_idle => Some(match front.reserved_at {
                    Some(at) => (
                        id,
                        st.idle_since.map_or(at, |idle| at.max(idle)),
                        crack_metrics::FirstAudioSince::Reserve,
                    ),
                    None => (
                        id,
                        tokio::time::Instant::now(),
                        crack_metrics::FirstAudioSince::Play,
                    ),
                }),
                (Some(id), _) => unheard.map(|(_, at, since)| (id, at, since)),
                (None, _) => {
                    st.idle_since =
                        Some(unheard.map_or_else(tokio::time::Instant::now, |(_, at, _)| at));
                    None
                },
            };
            st.playing = current;
            st.paused = false;
            st.looping = false;
            st.clock = st
                .entries
                .front()
                .filter(|_| current.is_some())
                .map(|front| Clock::new(&front.entry));
            // Playback stopped into loading entries: the end is owed if
            // they are all lost.
            if stopped && !st.entries.is_empty() {
                st.dry = true;
            }
            if let Some(id) = current {
                st.dry = false;
                st.end_reported = false;
                if st.prepared == Some(id) {
                    // The player uses its prepared track as it is.
                    st.prepared = None;
                }
                if let Some(request) = st
                    .entries
                    .front_mut()
                    .and_then(|item| Self::request(id, item, volume))
                {
                    self.send(Cmd::Play(request));
                    if st.hold {
                        st.paused = true;
                        st.cold_start = None;
                        self.send(Cmd::Pause);
                    }
                }
                st.hold = false;
            }
        }
        let next_at = st.next_up();
        let next = next_at.map(|at| st.entries[at].entry.id);
        if st.prepared.is_some() && st.prepared != next {
            st.prepared = None;
            self.send(Cmd::ForgetPrepared);
        }
        if let (Some(id), None, 0) = (next, st.prepared, st.halted) {
            if let Some(request) = next_at
                .and_then(|at| st.entries.get_mut(at))
                .and_then(|item| Self::request(id, item, volume))
            {
                self.send(Cmd::Prepare(request));
                st.prepared = Some(id);
            }
        }
        // The last loading entry was lost after playback stopped into it.
        // With a stopped track still departing, its `Ended` reports the end.
        if st.entries.is_empty() {
            st.hold = false;
        }
        if st.dry && st.entries.is_empty() {
            st.dry = false;
            if !st.end_due() && !st.end_reported {
                st.end_reported = true;
                let _ = self.announce.send(Announce::RanDry);
            }
        }
    }

    /// A player event, handled under the lock; maybe an announcement.
    fn on_event(&self, event: PlayerEvent) {
        let mut st = self.st();
        if st.dropped.is_some() {
            return;
        }
        match event {
            PlayerEvent::Ended(id, ending) => {
                if Self::starts_over(&st, id, &ending) {
                    if let EndKind::Failed { reason, error } = &ending.kind {
                        tracing::warn!(%id, ?reason, %error, "could not start at its place; playing from the top");
                    }
                    self.start_over(&mut st);
                    return;
                }
                // A failed track's wait goes on: `reconcile` hands it over.
                if !matches!(ending.kind, EndKind::Failed { .. })
                    && st.cold_start.is_some_and(|(started, ..)| started == id)
                {
                    st.cold_start = None;
                }
                let mut skipped_by = None;
                let moved = st.moved_away.remove(&id);
                let entry = if st.entries.front().is_some_and(|i| i.entry.id == id) {
                    let Some(item) = st.advance() else {
                        return;
                    };
                    if let (EndKind::Finished, Some(link)) = (&ending.kind, item.link) {
                        self.record_played(&mut st, item.block, item.entry.clone(), link);
                    }
                    self.forget_if_done(&mut st, item.block);
                    self.reconcile(&mut st, None);
                    item.entry
                } else if let Some(entry) = st.departing.remove(&id) {
                    st.stopped_at.remove(&id);
                    if let Some(skipped) = st.skipped.remove(&id) {
                        skipped_by = skipped.by;
                        if !matches!(ending.kind, EndKind::Failed { .. }) {
                            self.record_played(&mut st, skipped.block, entry.clone(), skipped.link);
                        }
                        self.forget_if_done(&mut st, skipped.block);
                    }
                    entry
                } else {
                    return;
                };
                let mut left = Self::left(&st);
                match left {
                    // An end reported as `Loading` is owed: the queue
                    // announces `RanDry` if the loads are lost.
                    Left::Loading => st.dry = true,
                    Left::Nothing if st.end_reported => left = Left::Departing,
                    Left::Nothing => st.end_reported = true,
                    Left::Ready | Left::Departing => {},
                }
                let _ = self.announce.send(Announce::Ended(Box::new(TrackEnded {
                    entry,
                    ending,
                    left,
                    skipped_by,
                    moved,
                })));
            },
            PlayerEvent::Playable(id) => {
                if let Some((_, at, since)) = st.cold_start.filter(|(started, ..)| *started == id) {
                    st.cold_start = None;
                    crack_metrics::first_audio(since, at.elapsed());
                }
                Self::started(&mut st, id);
                self.signal(&st, id, TrackSignal::Playable);
            },
            PlayerEvent::Errored(id, ending) => {
                // Nobody hears of a failure that is about to be retried.
                if !Self::starts_over(&st, id, &ending) {
                    self.signal(&st, id, TrackSignal::Errored(ending));
                }
            },
        }
    }

    /// `id` is ready: its clock runs, and its place has been used.
    fn started(st: &mut State, id: Uuid) {
        if st.playing != Some(id) {
            return;
        }
        let paused = st.paused;
        if let Some(clock) = st.clock.as_mut().filter(|c| c.id == id) {
            clock.playable = true;
            if !paused {
                clock.run();
            }
        }
        if let Some(front) = st.entries.front_mut() {
            front.entry.start_at = None;
        }
    }

    /// Whether `id`, ending so, is to be played again from the top: it is the
    /// current entry, was to start at a place, and never got there.
    fn starts_over(st: &State, id: Uuid, ending: &Ending) -> bool {
        let EndKind::Failed { reason, .. } = &ending.kind else {
            return false;
        };
        // A track readied ahead may say `Playable` before its seek is done.
        // The clock times the current entry and no other.
        st.clock.as_ref().is_some_and(|c| {
            c.id == id && c.starting && (!c.playable || *reason == FailReason::Seek)
        })
    }

    /// Play the current entry again, from the top, as the same entry.
    fn start_over(&self, st: &mut State) {
        let (volume, paused, looping) = (st.volume, st.paused, st.looping);
        let Some(front) = st.entries.front_mut() else {
            return;
        };
        front.entry.start_at = None;
        let clock = Clock::new(&front.entry);
        let request = Self::request(front.entry.id, front, volume);
        st.clock = Some(clock);
        if let Some(request) = request {
            self.send(Cmd::Play(request));
            if paused {
                self.send(Cmd::Pause);
            }
            if looping {
                self.send(Cmd::Looping(true));
            }
        }
    }

    fn signal(&self, st: &State, id: Uuid, signal: TrackSignal) {
        let known =
            st.departing.contains_key(&id) || st.entries.front().is_some_and(|i| i.entry.id == id);
        if known {
            let _ = self.announce.send(Announce::Signal(id, signal));
        }
    }
}

/// The swaps of a Fisher-Yates shuffle of `len` places.
fn fisher_yates_swaps<R>(len: usize, mut rng: R, mut swap: impl FnMut(usize, usize))
where
    R: rand::Rng + Sized,
{
    let mut index = len;
    while index >= 2 {
        index -= 1;
        swap(index, rng.random_range(0..(index + 1)));
    }
}

/// Runs commands against the player and feeds its events back, each channel
/// in the order it delivers. Events first: they only edit the list, so an
/// event already sent is always seen before a barrier behind it.
async fn drive(
    queue: Weak<GuildQueue>,
    player: Arc<dyn Player>,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    mut events: mpsc::UnboundedReceiver<PlayerEvent>,
) {
    loop {
        tokio::select! {
            biased;
            Some(event) = events.recv() => {
                let Some(queue) = queue.upgrade() else { return };
                queue.on_event(event);
            }
            cmd = cmds.recv() => {
                let Some(cmd) = cmd else { return };
                match cmd {
                    Cmd::Play(req) => player.play(req).await,
                    Cmd::Prepare(req) => player.prepare(req).await,
                    Cmd::ForgetPrepared => player.forget_prepared().await,
                    Cmd::Stop(id) => player.stop(id).await,
                    Cmd::Pause => player.pause().await,
                    Cmd::Resume => player.resume().await,
                    Cmd::Volume(v) => player.set_volume(v).await,
                    Cmd::Looping(on) => player.set_looping(on).await,
                    Cmd::Barrier(done) => {
                        let _ = done.send(());
                    },
                }
            }
        }
    }
}

/// Announces in order. A panicking listener is logged and stops nothing.
async fn listen(queue: Weak<GuildQueue>, mut announcements: mpsc::UnboundedReceiver<Announce>) {
    while let Some(announcement) = announcements.recv().await {
        let Some(queue) = queue.upgrade() else { return };
        match announcement {
            Announce::Barrier(done) => {
                let _ = done.send(());
            },
            // The bot has left: nobody is told of what the list did.
            _ if queue.st().dropped.is_some() => {},
            Announce::RanDry => {
                let listeners = queue.st().listeners.clone();
                for listener in listeners {
                    guarded("queue listener", listener.ran_dry()).await;
                }
            },
            Announce::Ended(ended) => {
                let (listeners, watchers) = {
                    let mut st = queue.st();
                    (
                        st.listeners.clone(),
                        st.watchers.remove(&ended.entry.id).unwrap_or_default(),
                    )
                };
                for listener in listeners {
                    guarded(
                        "queue listener",
                        listener.tracks_ended(std::slice::from_ref(&ended)),
                    )
                    .await;
                }
                let signal = TrackSignal::Ended(ended.ending.clone());
                for w in watchers.iter().filter(|w| w.kind == SignalKind::Ended) {
                    guarded("track listener", w.listener.signal(&signal)).await;
                }
            },
            Announce::Signal(id, signal) => {
                let kind = match signal {
                    TrackSignal::Playable => SignalKind::Playable,
                    TrackSignal::Errored(_) => SignalKind::Errored,
                    TrackSignal::Ended(_) => SignalKind::Ended,
                };
                let heard: Vec<Arc<dyn TrackListener>> = {
                    let st = queue.st();
                    st.watchers
                        .get(&id)
                        .map(|list| {
                            list.iter()
                                .filter(|w| w.kind == kind)
                                .map(|w| w.listener.clone())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                for listener in heard {
                    let answer = guarded("track listener", listener.signal(&signal)).await;
                    if answer == Some(Watch::Cancel) {
                        let mut st = queue.st();
                        if let Some(list) = st.watchers.get_mut(&id) {
                            list.retain(|w| w.kind != kind || !Arc::ptr_eq(&w.listener, &listener));
                        }
                    }
                }
            },
        }
    }
}

/// Await `fut`; a panic is logged and becomes `None`.
async fn guarded<T>(what: &str, fut: impl std::future::Future<Output = T>) -> Option<T> {
    match AssertUnwindSafe(fut).catch_unwind().await {
        Ok(value) => Some(value),
        Err(panic) => {
            tracing::error!(
                "{what} panicked; the queue goes on: {}",
                panic_message(panic.as_ref())
            );
            None
        },
    }
}

pub(crate) fn panic_message(panic: &(dyn Any + Send)) -> &str {
    if let Some(message) = panic.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message
    } else {
        "a panic with no message"
    }
}

/// What [`Queues::after_looks`] has waiting: the looks left, and what to run.
#[cfg(test)]
type AfterLooks = (usize, Box<dyn FnOnce() + Send>);

/// Every guild's queue. Cheap to clone; clones share the map.
#[derive(Clone)]
pub struct Queues {
    voices: Voices,
    map: Arc<DashMap<GuildId, Arc<GuildQueue>>>,
    /// The dropped lists whose songs are not all saved yet.
    leaving: Arc<DashMap<GuildId, Vec<Arc<GuildQueue>>>>,
    factory: PlayerFactory,
    #[cfg(test)]
    after_looks: Arc<Mutex<Option<AfterLooks>>>,
    #[cfg(any(test, feature = "test-support"))]
    fakes: Option<crate::music::player::FakePlayers>,
}

impl Queues {
    #[must_use]
    pub fn new(voices: Voices, factory: PlayerFactory) -> Self {
        Self {
            voices,
            map: Arc::default(),
            leaving: Arc::default(),
            factory,
            #[cfg(test)]
            after_looks: Arc::default(),
            #[cfg(any(test, feature = "test-support"))]
            fakes: None,
        }
    }

    /// Every guild gets a `FakePlayer`; see [`Queues::fake_player`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fake() -> Self {
        Self::fake_over(Voices::offline())
    }

    /// [`Queues::fake`], reading channels from `voices`: share the one a test's
    /// `MusicData` holds.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fake_over(voices: Voices) -> Self {
        let (factory, fakes) = crate::music::player::FakePlayer::factory();
        Self {
            fakes: Some(fakes),
            ..Self::new(voices, factory)
        }
    }

    /// The guild's fake player, making its queue first if need be.
    ///
    /// # Panics
    /// Not built by [`Queues::fake`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fake_player(&self, guild: GuildId) -> Arc<crate::music::player::FakePlayer> {
        let _ = self.get(guild);
        self.fakes
            .as_ref()
            .expect("Queues::fake_player needs Queues::fake")
            .of(guild)
            .expect("the factory made the guild's player")
    }

    /// The guild's queue, made on first use.
    #[must_use]
    pub fn get(&self, guild: GuildId) -> Arc<GuildQueue> {
        self.map
            .entry(guild)
            .or_insert_with(|| GuildQueue::new(guild, self.voices.of(guild), &self.factory))
            .clone()
    }

    /// How many entries the guild's queue holds, without making one.
    #[must_use]
    pub fn len_of(&self, guild: GuildId) -> usize {
        self.map.get(&guild).map_or(0, |q| q.len())
    }

    /// The guild's queue if one exists, without making one.
    pub fn existing(&self, guild: GuildId) -> Option<Arc<GuildQueue>> {
        let found = self.map.get(&guild).map(|q| q.clone());
        #[cfg(test)]
        self.looked();
        found
    }

    /// Run `then` after the `looks`th look at a list from now, live or left:
    /// what another thread could do in between. 0: nothing.
    #[cfg(test)]
    pub(crate) fn after_looks(&self, looks: usize, then: impl FnOnce() + Send + 'static) {
        let then: Box<dyn FnOnce() + Send> = Box::new(then);
        *self.after_looks.lock().unwrap() = (looks > 0).then_some((looks, then));
    }

    #[cfg(test)]
    fn looked(&self) {
        let due = {
            let mut waiting = self.after_looks.lock().unwrap();
            match waiting.as_mut() {
                Some((looks, _)) if *looks > 1 => {
                    *looks -= 1;
                    None
                },
                _ => waiting.take(),
            }
        };
        if let Some((_, then)) = due {
            then();
        }
    }

    /// Drop the guild's queue, keeping nothing: for where no shelf can be.
    pub(crate) fn remove(&self, guild: GuildId) {
        self.map.remove(&guild);
    }

    /// Drop the guild's queue, which `by` made the bot leave in `room`.
    /// Publishes nothing. The list is kept, frozen, among [`Self::leaving`]
    /// until [`Self::forget`]: there is no moment at which its songs are in
    /// neither. Returns it, with whose songs are in it.
    pub fn discard(
        &self,
        guild: GuildId,
        by: &Actor,
        room: Option<ChannelId>,
    ) -> Option<(Arc<GuildQueue>, Vec<UserId>)> {
        let queue = self.existing(guild)?;
        let owners = queue.freeze(by, room);
        self.leaving.entry(guild).or_default().push(queue.clone());
        self.map
            .remove_if(&guild, |_, now| Arc::ptr_eq(now, &queue));
        Some((queue, owners))
    }

    /// The guild's dropped lists that are still kept.
    #[must_use]
    pub fn leaving(&self, guild: GuildId) -> Vec<Arc<GuildQueue>> {
        let found = self
            .leaving
            .get(&guild)
            .map_or_else(Vec::new, |q| q.clone());
        #[cfg(test)]
        self.looked();
        found
    }

    /// Let go of a dropped list.
    pub(crate) fn forget(&self, queue: &Arc<GuildQueue>) {
        let guild = queue.guild();
        if let Some(mut kept) = self.leaving.get_mut(&guild) {
            kept.retain(|q| !Arc::ptr_eq(q, queue));
        }
        self.leaving.remove_if(&guild, |_, kept| kept.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::player::{FakeCall, FakePlayer};
    use crate::music::{audit::BotReason, view::Ending};
    use crack_common::failure::FailReason;
    use serenity::async_trait;
    use songbird::input::AuxMetadata;
    use std::sync::atomic::{AtomicBool, Ordering};

    const G: GuildId = GuildId::new(1);
    const SECS: fn(u64) -> Duration = Duration::from_secs;

    fn queue() -> (Arc<GuildQueue>, Arc<FakePlayer>) {
        let (factory, fakes) = FakePlayer::factory();
        let q = GuildQueue::new(G, Voices::offline().of(G), &factory);
        let fake = fakes.of(G).expect("the factory made a player");
        (q, fake)
    }

    fn entry(title: &str) -> NewEntry {
        NewEntry {
            entry: QueueEntry::new(
                Uuid::new_v4(),
                Some(AuxMetadata {
                    title: Some(title.to_string()),
                    duration: Some(SECS(200)),
                    ..AuxMetadata::default()
                }),
                None,
            ),
            source: PlaySource::url(format!("https://example.invalid/{title}")),
        }
    }

    /// Push entries titled by `titles`; their ids.
    fn push(q: &GuildQueue, titles: &[&str]) -> Vec<Uuid> {
        let new: Vec<NewEntry> = titles.iter().map(|t| entry(t)).collect();
        q.push_back(NewBlock::of(&new), new)
            .1
            .iter()
            .map(|e| e.id)
            .collect()
    }

    fn ids(q: &GuildQueue) -> Vec<Uuid> {
        q.entries().iter().map(|e| e.id).collect()
    }

    fn play_of(calls: &[FakeCall]) -> Vec<Uuid> {
        calls
            .iter()
            .filter_map(|c| match c {
                FakeCall::Play { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[derive(Default)]
    struct Heard {
        list: Mutex<Vec<TrackEnded>>,
        dry: std::sync::atomic::AtomicUsize,
    }

    impl Heard {
        fn ended(&self) -> Vec<TrackEnded> {
            self.list.lock().unwrap().clone()
        }
        fn ran_dry(&self) -> usize {
            self.dry.load(Ordering::SeqCst)
        }
        fn ids(&self) -> Vec<Uuid> {
            self.ended().iter().map(|e| e.entry.id).collect()
        }
    }

    #[async_trait]
    impl QueueListener for Heard {
        async fn tracks_ended(&self, ended: &[TrackEnded]) {
            self.list.lock().unwrap().extend_from_slice(ended);
        }
        async fn ran_dry(&self) {
            self.dry.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Boom(AtomicBool);

    #[async_trait]
    impl QueueListener for Boom {
        async fn tracks_ended(&self, _ended: &[TrackEnded]) {
            if !self.0.swap(true, Ordering::SeqCst) {
                panic!("the listener broke");
            }
        }
    }

    struct Signals {
        heard: Mutex<Vec<TrackSignal>>,
        answer: Watch,
    }

    impl Signals {
        fn new(answer: Watch) -> Arc<Self> {
            Arc::new(Self {
                heard: Mutex::default(),
                answer,
            })
        }
        fn heard(&self) -> Vec<TrackSignal> {
            self.heard.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl TrackListener for Signals {
        async fn signal(&self, signal: &TrackSignal) -> Watch {
            self.heard.lock().unwrap().push(signal.clone());
            self.answer
        }
    }

    #[tokio::test]
    async fn the_first_entry_plays_and_the_second_is_prepared() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        assert_eq!(
            fake.calls(),
            vec![
                FakeCall::Play {
                    id: v[0],
                    link: PlayLink::Url("https://example.invalid/a".into()),
                    warm: false,
                    volume: None,
                    preload_at: Some(SECS(190)),
                    start_at: None,
                },
                FakeCall::Prepare { id: v[1] },
            ]
        );
    }

    fn loading(label: &str) -> NewBlock {
        NewBlock {
            owner: Requester::Auto,
            label: label.into(),
            loading: true,
        }
    }

    fn block_of_new(new: &[NewEntry]) -> NewBlock {
        NewBlock::of(new)
    }

    #[tokio::test]
    async fn one_insert_makes_one_block() {
        let (q, _fake) = queue();
        let v = push(&q, &["a", "b", "c"]);
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].remaining, v);
        assert!(!blocks[0].loading);
        assert_eq!(blocks[0].label, "a");
        assert_eq!(blocks[0].owner, Requester::Auto);
        assert_eq!(q.block_of(v[1]), Some(blocks[0].id));
    }

    #[tokio::test]
    async fn two_inserts_make_two_blocks() {
        let (q, _fake) = queue();
        let a = push(&q, &["a1", "a2"]);
        let b = push(&q, &["b1"]);
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].remaining, a);
        assert_eq!(blocks[1].remaining, b);
        assert_ne!(blocks[0].id, blocks[1].id);
    }

    #[tokio::test]
    async fn append_to_follows_the_blocks_last_item() {
        let (q, _fake) = queue();
        let p_new = vec![entry("p1"), entry("p2")];
        let (p, p_added) = q.push_back(loading("p"), p_new);
        let s = push(&q, &["s1"]);
        let p3 = q.append_to(p, vec![entry("p3")]);
        let want: Vec<Uuid> = p_added
            .iter()
            .chain(&p3)
            .map(|e| e.id)
            .chain(s.iter().copied())
            .collect();
        assert_eq!(ids(&q), want);
        let blocks = q.blocks();
        assert_eq!(blocks[0].id, p);
        assert_eq!(blocks[0].remaining.len(), 3);
        assert!(blocks[0].loading);
    }

    #[tokio::test]
    async fn append_to_a_block_with_nothing_left_goes_to_the_end() {
        let (q, _fake) = queue();
        let (p, p_added) = q.push_back(loading("p"), vec![entry("p1"), entry("p2")]);
        let s = push(&q, &["s1", "s2"]);
        for e in &p_added {
            q.remove_by_id(e.id).expect("queued");
        }
        assert_eq!(ids(&q), s);
        let p3 = q.append_to(p, vec![entry("p3")]);
        assert_eq!(ids(&q), vec![s[0], s[1], p3[0].id]);
        let block = q.blocks().into_iter().find(|b| b.id == p).expect("kept");
        assert_eq!(block.remaining, vec![p3[0].id]);
    }

    #[tokio::test]
    async fn append_to_an_unknown_block_makes_a_new_block_at_the_end() {
        let (q, _fake) = queue();
        let a = push(&q, &["a"]);
        let added = q.append_to(Uuid::new_v4(), vec![entry("x"), entry("y")]);
        assert_eq!(added.len(), 2);
        assert_eq!(ids(&q), vec![a[0], added[0].id, added[1].id]);
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1].remaining, vec![added[0].id, added[1].id]);
    }

    #[tokio::test]
    async fn a_finished_empty_block_is_dropped() {
        let (q, _fake) = queue();
        let a = push(&q, &["a"]);
        let (p, added) = q.push_back(loading("p"), vec![entry("p1")]);
        q.remove_by_id(added[0].id).expect("queued");
        // Still loading: kept, empty, last.
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1].id, p);
        assert!(blocks[1].remaining.is_empty());
        q.finish_block(p);
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].remaining, a);
    }

    #[tokio::test]
    async fn a_block_ends_with_its_last_track_unless_it_played_something() {
        let (q, fake) = queue();
        let v = push(&q, &["a"]);
        q.settled().await;
        fake.fail(v[0], "broken");
        q.settled().await;
        assert!(q.blocks().is_empty());
    }

    fn played_ids(q: &GuildQueue) -> Vec<Vec<Uuid>> {
        q.blocks()
            .iter()
            .map(|b| b.played.iter().map(|e| e.id).collect())
            .collect()
    }

    #[tokio::test]
    async fn a_finished_track_is_kept_on_its_block() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        fake.finish(v[0], SECS(200));
        q.settled().await;
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].played.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![v[0]]
        );
        assert_eq!(blocks[0].remaining, vec![v[1]]);
    }

    #[tokio::test]
    async fn a_skipped_track_is_kept() {
        let (q, _fake) = queue();
        let v = push(&q, &["a"]);
        q.settled().await;
        // The block's only item: the block must outlive the removal.
        q.skip_current(None);
        q.settled().await;
        assert_eq!(played_ids(&q), vec![vec![v[0]]]);
    }

    #[tokio::test]
    async fn a_failed_track_is_not_kept() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        fake.fail(v[0], "broken");
        q.settled().await;
        assert_eq!(played_ids(&q), vec![Vec::<Uuid>::new()]);
    }

    #[tokio::test]
    async fn a_stopped_queue_keeps_nothing_new() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        fake.finish(v[0], SECS(200));
        q.settled().await;
        q.stop_all();
        q.settled().await;
        // Only what was played before the stop remains.
        assert_eq!(played_ids(&q), vec![vec![v[0]]]);
    }

    #[tokio::test]
    async fn a_removed_current_track_is_not_kept_and_its_end_is_harmless() {
        let (q, _fake) = queue();
        let v = push(&q, &["a"]);
        q.settled().await;
        // Removing the only item drops the block while `a` is departing.
        q.remove_at(0);
        assert!(q.blocks().is_empty());
        q.settled().await;
        assert!(q.blocks().is_empty());
        assert!(q.previous().is_none());
        assert!(!ids(&q).contains(&v[0]));
    }

    #[tokio::test]
    async fn a_skipped_track_that_fails_while_leaving_is_not_kept() {
        let (q, fake) = queue();
        fake.auto_end_on_stop(false);
        let v = push(&q, &["a"]);
        q.settled().await;
        q.skip_current(None);
        fake.fail(v[0], "broken");
        q.settled().await;
        assert!(q.blocks().is_empty());
    }

    #[tokio::test]
    async fn a_game_clip_is_not_kept_as_played() {
        let (q, fake) = queue();
        q.set_game(true);
        let v = push(&q, &["clip"]);
        q.settled().await;
        fake.finish(v[0], SECS(1));
        q.settled().await;
        assert!(played_ids(&q).iter().all(Vec::is_empty));
        assert!(q.last_played().is_none());
        assert!(q.previous().is_none());
    }

    #[tokio::test]
    async fn the_last_played_track_is_remembered() {
        let (q, fake) = queue();
        let v = push(&q, &["a"]);
        q.settled().await;
        fake.finish(v[0], SECS(1));
        q.settled().await;
        assert_eq!(q.last_played().map(|e| e.id), Some(v[0]));
    }

    #[tokio::test]
    async fn history_is_capped_across_the_queue() {
        let (q, fake) = queue();
        let mut all = Vec::new();
        for n in 0..PLAYED_CAP + 5 {
            let v = push(&q, &[&format!("t{n}")]);
            q.settled().await;
            fake.finish(v[0], SECS(1));
            q.settled().await;
            all.push(v[0]);
        }
        let kept: Vec<Uuid> = q
            .blocks()
            .iter()
            .flat_map(|b| b.played.iter().map(|e| e.id))
            .collect();
        assert_eq!(kept.len(), PLAYED_CAP);
        assert_eq!(kept, all[5..].to_vec());
        // The blocks of the five oldest are gone with them.
        assert_eq!(q.blocks().len(), PLAYED_CAP);
    }

    #[tokio::test]
    async fn a_blocks_play_count_and_time_are_not_trimmed_with_its_history() {
        let (q, fake) = queue();
        let n = PLAYED_CAP + 20;
        let titles: Vec<String> = (0..n + 1).map(|i| format!("t{i}")).collect();
        let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
        let v = push(&q, &refs);
        for id in &v[..n] {
            q.settled().await;
            fake.finish(*id, SECS(1));
        }
        q.settled().await;
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].played.len(), PLAYED_CAP);
        assert_eq!(blocks[0].played_count, n);
        assert_eq!(blocks[0].played_time, SECS(200 * n as u64));
        assert_eq!(blocks[0].played_unknown, 0);
        // Taking one back un-counts it.
        q.previous().expect("the last was played");
        let blocks = q.blocks();
        assert_eq!(blocks[0].played_count, n - 1);
        assert_eq!(blocks[0].played_time, SECS(200 * (n as u64 - 1)));
    }

    #[tokio::test]
    async fn previous_brings_back_the_blocks_last_played() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b", "c"]);
        q.settled().await;
        fake.finish(v[0], SECS(200));
        q.settled().await;
        let back = q.previous().expect("a was played");
        assert_eq!(back.id, v[0]);
        q.settled().await;
        assert_eq!(ids(&q), v);
        assert!(q.blocks()[0].played.is_empty());
        let calls = fake.calls();
        let tail: Vec<&FakeCall> = calls
            .iter()
            .filter(|c| matches!(c, FakeCall::Stop(_) | FakeCall::Play { .. }))
            .collect();
        assert_eq!(tail[tail.len() - 2], &FakeCall::Stop(v[1]));
        assert!(
            matches!(tail[tail.len() - 1], FakeCall::Play { id, link, .. }
            if *id == v[0] && *link == PlayLink::Url("https://example.invalid/a".into()))
        );
    }

    #[tokio::test]
    async fn previous_with_no_history_is_none() {
        let (q, _fake) = queue();
        assert!(q.previous().is_none());
        push(&q, &["a"]);
        assert!(q.previous().is_none());
    }

    #[tokio::test]
    async fn previous_falls_back_to_the_queues_most_recent() {
        let (q, fake) = queue();
        let a = push(&q, &["a"]);
        let b = push(&q, &["b"]);
        q.settled().await;
        fake.finish(a[0], SECS(1));
        q.settled().await;
        // `b` is current; its block has played nothing, `a`'s block has.
        let back = q.previous().expect("the queue played a");
        assert_eq!(back.id, a[0]);
        q.settled().await;
        assert_eq!(ids(&q), vec![a[0], b[0]]);
    }

    #[tokio::test]
    async fn the_player_sees_the_same_commands_as_before() {
        let (q, fake) = queue();
        let new = vec![entry("a"), entry("b")];
        let (_, added) = q.insert_at(5, block_of_new(&new), new);
        let c = q.push_back(loading("c"), vec![entry("c")]).1;
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![added[0].id]);
        assert_eq!(
            fake.calls().last(),
            Some(&FakeCall::Prepare { id: added[1].id })
        );
        assert_eq!(ids(&q), vec![added[0].id, added[1].id, c[0].id]);
    }

    #[tokio::test]
    async fn an_end_starts_the_next_without_a_new_prepare_of_it() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b", "c"]);
        q.settled().await;
        fake.clear_calls();
        fake.finish(v[0], SECS(200));
        q.settled().await;
        let calls = fake.calls();
        assert!(matches!(&calls[0], FakeCall::Play { id, .. } if *id == v[1]));
        assert_eq!(calls[1], FakeCall::Prepare { id: v[2] });
        assert_eq!(calls.len(), 2);
        assert_eq!(ids(&q), vec![v[1], v[2]]);
    }

    #[tokio::test]
    async fn a_failed_track_advances() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b"]);
        fake.fail(v[0], "boom");
        q.settled().await;
        assert_eq!(ids(&q), vec![v[1]]);
        let ended = heard.ended();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].entry.id, v[0]);
        assert!(matches!(&ended[0].ending.kind, EndKind::Failed { error, .. } if error == "boom"));
    }

    /// The list the bot left is kept as it was until its songs are saved.
    #[tokio::test]
    async fn a_player_event_that_reaches_a_dropped_list_changes_nothing() {
        let (q, _fake) = queue();
        let before = push(&q, &["a", "b"]);
        q.freeze(&Actor::bot(crate::music::audit::BotReason::Kicked), None);
        let ending = Ending {
            play_time: SECS(1),
            position: SECS(1),
            kind: EndKind::Finished,
        };
        q.on_event(PlayerEvent::Ended(before[0], ending));
        assert_eq!(ids(&q), before);
        assert!(played_ids(&q).iter().all(Vec::is_empty));
    }

    #[tokio::test]
    async fn a_stale_event_is_ignored() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        let ending = Ending {
            play_time: SECS(1),
            position: SECS(1),
            kind: EndKind::Finished,
        };
        fake.emit(PlayerEvent::Ended(Uuid::new_v4(), ending.clone()));
        fake.emit(PlayerEvent::Ended(v[1], ending));
        q.settled().await;
        assert_eq!(ids(&q), v);
        assert!(heard.ended().is_empty());
    }

    #[tokio::test]
    async fn a_duplicate_end_advances_once() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b", "c"]);
        fake.finish(v[0], SECS(1));
        fake.finish(v[0], SECS(1));
        q.settled().await;
        assert_eq!(ids(&q), vec![v[1], v[2]]);
        assert_eq!(heard.ids(), vec![v[0]]);
    }

    #[tokio::test]
    async fn a_skip_departs_and_is_announced_once_with_the_players_times() {
        let (q, fake) = queue();
        fake.auto_end_on_stop(false);
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        fake.clear_calls();
        assert_eq!(q.skip_current(None).map(|e| e.id), Some(v[0]));
        q.settled().await;
        let calls = fake.calls();
        assert_eq!(calls[0], FakeCall::Stop(v[0]));
        assert!(matches!(&calls[1], FakeCall::Play { id, .. } if *id == v[1]));
        assert_eq!(calls.len(), 2);
        assert!(heard.ended().is_empty());
        let ending = Ending {
            play_time: SECS(30),
            position: SECS(30),
            kind: EndKind::Stopped,
        };
        fake.emit(PlayerEvent::Ended(v[0], ending.clone()));
        fake.emit(PlayerEvent::Ended(v[0], ending.clone()));
        q.settled().await;
        let ended = heard.ended();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].entry.id, v[0]);
        assert_eq!(ended[0].ending, ending);
    }

    #[tokio::test]
    async fn a_skip_while_paused_plays_the_next() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        assert!(q.set_paused(true));
        q.skip_current(None);
        q.settled().await;
        assert!(!q.paused());
        let calls = fake.calls();
        assert!(play_of(&calls).contains(&v[1]));
        let resumes = calls.iter().filter(|c| **c == FakeCall::Resume).count();
        assert_eq!(resumes, 0);
    }

    #[tokio::test]
    async fn a_skip_during_prepare_uses_the_prepared_entry() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        fake.clear_calls();
        q.skip_current(None);
        q.settled().await;
        let calls = fake.calls();
        let play = calls
            .iter()
            .position(|c| matches!(c, FakeCall::Play { id, .. } if *id == v[1]))
            .expect("b is played");
        assert!(!calls[..play].contains(&FakeCall::ForgetPrepared));
    }

    #[tokio::test]
    async fn the_prepared_entry_follows_every_reorder() {
        let (q, fake) = queue();
        push(&q, &["a", "b", "c", "d"]);
        q.settled().await;
        type Change = Box<dyn Fn(&GuildQueue)>;
        let steps: [(&str, Change); 4] = [
            (
                "move",
                Box::new(|q| {
                    q.move_entry(3, 1);
                }),
            ),
            (
                "remove",
                Box::new(|q| {
                    q.remove_at(1);
                }),
            ),
            (
                "insert",
                Box::new(|q| {
                    let new = vec![entry("e")];
                    q.insert_at(1, NewBlock::of(&new), new);
                }),
            ),
            (
                "shuffle",
                Box::new(|q| {
                    q.shuffle_upcoming();
                }),
            ),
        ];
        for (label, change) in steps {
            let before = ids(&q)[1];
            fake.clear_calls();
            change(&q);
            q.settled().await;
            let after = ids(&q)[1];
            let calls = fake.calls();
            if after == before {
                assert!(calls.is_empty(), "{label}: {calls:?}");
            } else {
                assert_eq!(
                    calls,
                    vec![FakeCall::ForgetPrepared, FakeCall::Prepare { id: after }],
                    "{label}"
                );
            }
        }
    }

    #[tokio::test]
    async fn repeat_is_cleared_when_the_track_changes() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        assert!(q.set_looping(true));
        q.settled().await;
        assert!(fake.calls().contains(&FakeCall::Looping(true)));
        fake.clear_calls();
        fake.finish(v[0], SECS(1));
        q.settled().await;
        assert!(!q.looping());
        assert!(!fake
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Looping(_))));
    }

    #[tokio::test]
    async fn stop_empties_the_queue_and_announces_only_the_current() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b", "c"]);
        q.set_paused(true);
        q.set_looping(true);
        assert_eq!(q.stop_all(), 3);
        q.settled().await;
        let calls = fake.calls();
        assert_eq!(
            calls[calls.len() - 2..],
            [FakeCall::Stop(v[0]), FakeCall::ForgetPrepared]
        );
        assert_eq!(heard.ids(), vec![v[0]]);
        assert!(q.is_empty());
        assert!(!q.paused() && !q.looping());
    }

    #[tokio::test]
    async fn removing_an_upcoming_entry_announces_nothing() {
        let (q, _fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b", "c"]);
        assert_eq!(
            q.remove_by_id(v[2]).map(|(e, i)| (e.id, i)),
            Some((v[2], 2))
        );
        assert_eq!(q.remove_at(1).map(|e| e.id), Some(v[1]));
        q.settled().await;
        assert_eq!(ids(&q), vec![v[0]]);
        assert!(heard.ended().is_empty());
    }

    #[tokio::test]
    async fn the_volume_rides_on_the_next_play() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        q.set_volume(0.3);
        q.settled().await;
        assert!(fake.calls().contains(&FakeCall::Volume(0.3)));
        fake.clear_calls();
        fake.finish(v[0], SECS(1));
        q.settled().await;
        assert!(matches!(
            &fake.calls()[0],
            FakeCall::Play { id, volume: Some(vol), .. } if *id == v[1] && (*vol - 0.3).abs() < f32::EPSILON
        ));
    }

    #[tokio::test]
    async fn a_watcher_hears_playable_and_the_end_then_is_dropped() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        let w = Signals::new(Watch::Keep);
        q.watch(v[0], &[SignalKind::Playable, SignalKind::Ended], w.clone())
            .expect("a is current");
        fake.playable(v[0]);
        fake.finish(v[0], SECS(2));
        q.settled().await;
        let heard = w.heard();
        assert_eq!(heard.len(), 2);
        assert_eq!(heard[0], TrackSignal::Playable);
        assert!(matches!(heard[1], TrackSignal::Ended(_)));
        // Dropped after its end: the id is gone, so watching it is refused.
        assert!(q.watch(v[0], &[SignalKind::Ended], w).is_err());
    }

    #[tokio::test]
    async fn a_watcher_on_a_skipped_entry_still_hears_its_end() {
        let (q, fake) = queue();
        fake.auto_end_on_stop(false);
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b"]);
        q.settled().await;
        let w = Signals::new(Watch::Keep);
        q.watch(v[0], &[SignalKind::Ended], w.clone())
            .expect("a is current");
        assert_eq!(q.skip_current(None).map(|e| e.id), Some(v[0]));
        q.settled().await;
        assert!(w.heard().is_empty(), "the skip alone is not the end");
        fake.finish(v[0], SECS(2));
        q.settled().await;
        let told = w.heard();
        assert_eq!(told.len(), 1);
        assert!(matches!(told[0], TrackSignal::Ended(_)));
        assert_eq!(heard.ids(), vec![v[0]]);
    }

    #[tokio::test]
    async fn a_cancelled_watcher_hears_no_more() {
        let (q, fake) = queue();
        let v = push(&q, &["a"]);
        let w = Signals::new(Watch::Cancel);
        q.watch(v[0], &[SignalKind::Playable], w.clone()).unwrap();
        fake.playable(v[0]);
        q.settled().await;
        fake.playable(v[0]);
        q.settled().await;
        assert_eq!(w.heard(), vec![TrackSignal::Playable]);
    }

    #[tokio::test]
    async fn watching_an_unknown_id_is_refused() {
        let (q, _fake) = queue();
        let w = Signals::new(Watch::Keep);
        assert!(q.watch(Uuid::new_v4(), &[SignalKind::Ended], w).is_err());
        assert!(q.stop_entry(Uuid::new_v4()).is_err());
    }

    #[tokio::test]
    async fn stopping_an_entry_departs_the_current_and_drops_an_upcoming() {
        let (q, _fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b", "c"]);
        q.stop_entry(v[2]).unwrap();
        q.stop_entry(v[0]).unwrap();
        q.settled().await;
        assert_eq!(ids(&q), vec![v[1]]);
        assert_eq!(heard.ids(), vec![v[0]]);
    }

    #[tokio::test]
    async fn a_panicking_listener_does_not_stop_the_queue() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(Arc::new(Boom(AtomicBool::new(false))));
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b"]);
        fake.finish(v[0], SECS(1));
        fake.finish(v[1], SECS(1));
        q.settled().await;
        assert_eq!(heard.ids(), v);
        assert!(q.is_empty());
    }

    #[tokio::test]
    async fn seek_waits_for_the_play_to_reach_the_player() {
        let (q, fake) = queue();
        let v = push(&q, &["a"]);
        assert_eq!(q.seek(v[0], SECS(5), None).await, SeekOutcome::Done);
        let calls = fake.calls();
        assert!(matches!(&calls[0], FakeCall::Play { id, .. } if *id == v[0]));
        assert_eq!(calls[1], FakeCall::Seek(v[0], SECS(5)));
        assert_eq!(
            q.seek(Uuid::new_v4(), SECS(5), Some(SECS(1))).await,
            SeekOutcome::Failed
        );
        fake.set_seek_result(Err(TrackGone("no".into())));
        assert_eq!(q.seek(v[0], SECS(5), None).await, SeekOutcome::Failed);
    }

    #[tokio::test]
    async fn playback_reads_flags_from_the_queue_and_position_from_the_player() {
        let (q, fake) = queue();
        let v = push(&q, &["a", "b"]);
        fake.set_progress(Some(Progress {
            position: SECS(12),
            play_time: SECS(15),
            volume: 1.0,
        }));
        q.set_paused(true);
        let expected = Playback {
            position: SECS(12),
            play_time: SECS(15),
            playing: false,
            paused: true,
            looping: false,
        };
        assert_eq!(q.playback().await, Some(expected));
        assert_eq!(q.playback_of(v[0]).await, Some(expected));
        assert_eq!(q.playback_of(v[1]).await, None);
        let (view, playback) = q.view_and_playback().await;
        assert_eq!(view.len(), 2);
        assert_eq!(playback, Some(expected));
        let (cur, playback) = q.current_and_playback().await.unwrap();
        assert_eq!(cur.id, v[0]);
        assert_eq!(playback, Some(expected));
        assert_eq!(q.progress().await.map(|p| p.position), Some(SECS(12)));
    }

    #[tokio::test]
    async fn playback_is_none_when_the_player_does_not_answer() {
        let (q, _fake) = queue();
        assert_eq!(q.playback().await, None);
        push(&q, &["a"]);
        assert_eq!(q.playback().await, None);
    }

    struct PendingPlayer;

    #[async_trait]
    impl Player for PendingPlayer {
        async fn play(&self, _req: PlayRequest) {
            std::future::pending::<()>().await;
        }
        async fn prepare(&self, _req: PlayRequest) {}
        async fn forget_prepared(&self) {}
        async fn stop(&self, _id: Uuid) {}
        async fn pause(&self) {}
        async fn resume(&self) {}
        async fn set_volume(&self, _volume: f32) {}
        async fn set_looping(&self, _on: bool) {}
        async fn seek(&self, _id: Uuid, _to: Duration) -> Result<(), TrackGone> {
            Ok(())
        }
        async fn progress(&self, _id: Uuid) -> Option<Progress> {
            None
        }
    }

    #[tokio::test]
    async fn changes_do_not_wait_on_the_player() {
        let factory: PlayerFactory = Arc::new(|_guild, _events| Arc::new(PendingPlayer));
        let q = GuildQueue::new(G, Voices::offline().of(G), &factory);
        let v = push(&q, &["a", "b", "c"]);
        assert_eq!(ids(&q), v);
        assert_eq!(q.skip_current(None).map(|e| e.id), Some(v[0]));
        assert_eq!(ids(&q), vec![v[1], v[2]]);
        assert_eq!(q.stop_all(), 2);
        assert!(q.entries().is_empty());
    }

    #[tokio::test]
    async fn a_seek_times_out_when_the_player_hangs() {
        let factory: PlayerFactory = Arc::new(|_guild, _events| Arc::new(PendingPlayer));
        let q = GuildQueue::new(G, Voices::offline().of(G), &factory);
        let v = push(&q, &["a"]);
        assert_eq!(
            q.seek(v[0], SECS(5), Some(Duration::from_millis(50))).await,
            SeekOutcome::TimedOut
        );
    }

    #[tokio::test]
    async fn discard_drops_the_queue_and_announces_nothing() {
        let queues = Queues::fake();
        let q = queues.get(G);
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        push(&q, &["a", "b"]);
        assert_eq!(queues.len_of(G), 2);
        let by = Actor::bot(crate::music::audit::BotReason::Kicked);
        queues.discard(G, &by, None);
        assert_eq!(queues.len_of(G), 0);
        assert!(!Arc::ptr_eq(&q, &queues.get(G)));
        drop(q);
        tokio::task::yield_now().await;
        assert!(heard.ended().is_empty());
    }

    #[tokio::test]
    async fn drain_removes_a_clamped_range_and_departs_the_current() {
        let (q, _fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b", "c", "d"]);
        assert_eq!(q.drain(2..9), 2);
        assert_eq!(ids(&q), vec![v[0], v[1]]);
        assert_eq!(q.drain(5..7), 0);
        assert_eq!(q.drain(0..1), 1);
        q.settled().await;
        assert_eq!(ids(&q), vec![v[1]]);
        assert_eq!(heard.ids(), vec![v[0]]);
    }

    #[tokio::test]
    async fn queues_get_returns_the_same_queue() {
        let queues = Queues::fake();
        assert!(Arc::ptr_eq(&queues.get(G), &queues.get(G)));
        assert_eq!(queues.len_of(GuildId::new(9)), 0);
    }

    #[tokio::test]
    async fn the_fake_registry_hands_back_each_guilds_player() {
        let queues = Queues::fake();
        let (a, b) = (GuildId::new(1), GuildId::new(2));
        let fa = queues.fake_player(a);
        assert!(Arc::ptr_eq(&fa, &queues.fake_player(a)));
        assert!(!Arc::ptr_eq(&fa, &queues.fake_player(b)));
        push(&queues.get(a), &["x"]);
        queues.get(a).settled().await;
        assert_eq!(fa.calls().len(), 1);
        assert!(queues.fake_player(b).calls().is_empty());
    }

    // ---- round-robin ----

    fn user(n: u64) -> Requester {
        Requester::User(serenity::all::UserId::new(n))
    }

    /// Queue `titles` as one block asked for by `who`.
    fn push_by(q: &GuildQueue, who: Requester, titles: &[&str]) -> Vec<Uuid> {
        let new: Vec<NewEntry> = titles
            .iter()
            .map(|t| {
                let mut n = entry(t);
                n.entry.requester = Some(who);
                n
            })
            .collect();
        q.push_back(NewBlock::of(&new), new)
            .1
            .iter()
            .map(|e| e.id)
            .collect()
    }

    fn stored_ids(q: &GuildQueue) -> Vec<Uuid> {
        q.stored().iter().map(|e| e.id).collect()
    }

    /// a1 a2 a3 (A), b1 (B), c1 c2 (C), in round-robin.
    fn worked_example() -> (Arc<GuildQueue>, Arc<FakePlayer>, [Vec<Uuid>; 3]) {
        let (q, fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let a = push_by(&q, user(10), &["a1", "a2", "a3"]);
        let b = push_by(&q, user(20), &["b1"]);
        let c = push_by(&q, user(30), &["c1", "c2"]);
        (q, fake, [a, b, c])
    }

    #[tokio::test]
    async fn round_robin_plays_the_worked_example() {
        let (q, fake, [a, b, c]) = worked_example();
        let want = vec![a[0], b[0], c[0], a[1], c[1], a[2]];
        assert_eq!(ids(&q), want);
        assert_eq!(q.len(), 6);
        assert_eq!(q.current().map(|e| e.id), Some(a[0]));
        for id in &want {
            q.settled().await;
            fake.finish(*id, SECS(1));
        }
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), want);
        assert!(q.is_empty());
    }

    #[tokio::test]
    async fn a_newcomer_joins_the_end_of_the_round() {
        let (q, _fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let a = push_by(&q, user(10), &["a1", "a2"]);
        let b = push_by(&q, user(20), &["b1"]);
        assert_eq!(ids(&q), vec![a[0], b[0], a[1]]);
        let c = push_by(&q, user(30), &["c1"]);
        assert_eq!(ids(&q), vec![a[0], b[0], c[0], a[1]]);
    }

    #[tokio::test]
    async fn play_next_is_the_front_of_your_own_lane() {
        let (q, _fake, [a, b, c]) = worked_example();
        let mut n = entry("a-next");
        n.entry.requester = Some(user(10));
        let next = n.entry.id;
        q.insert_at(1, NewBlock::of(std::slice::from_ref(&n)), vec![n]);
        // Storage: before A's first upcoming item. Play: A's next turn.
        assert_eq!(
            stored_ids(&q),
            vec![a[0], next, a[1], a[2], b[0], c[0], c[1]]
        );
        assert_eq!(ids(&q), vec![a[0], b[0], c[0], next, c[1], a[1], a[2]]);
    }

    #[tokio::test]
    async fn play_next_for_an_owner_with_no_upcoming_goes_to_the_storage_end() {
        let (q, _fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let a = push_by(&q, user(10), &["a1"]);
        let b = push_by(&q, user(20), &["b1", "b2"]);
        let mut n = entry("a-next");
        n.entry.requester = Some(user(10));
        let next = n.entry.id;
        q.insert_at(1, NewBlock::of(std::slice::from_ref(&n)), vec![n]);
        assert_eq!(stored_ids(&q), vec![a[0], b[0], b[1], next]);
        assert_eq!(ids(&q), vec![a[0], b[0], next, b[1]]);
    }

    #[tokio::test]
    async fn a_moved_track_joins_the_block_it_lands_in() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, _fake) = queue();
            q.set_mode(mode);
            let a = push_by(&q, user(10), &["a1", "a2", "a3"]);
            let b = push_by(&q, user(20), &["b1"]);
            let c = push_by(&q, user(30), &["c1", "c2"]);
            let before = ids(&q);
            let at = before.iter().position(|i| *i == a[2]).unwrap();
            // Where c2 stands once a3 is out of the list.
            let to = before
                .iter()
                .filter(|i| **i != a[2])
                .position(|i| *i == c[1])
                .unwrap();
            let moved = q.move_entry(at, to).expect("moved");
            assert_eq!(moved.id, a[2]);
            assert_eq!(q.block_of(a[2]), q.block_of(c[1]), "{mode}");
            assert_ne!(q.block_of(a[2]), q.block_of(a[1]), "{mode}");
            let after = ids(&q);
            assert_eq!(after.iter().position(|i| *i == a[2]), Some(to), "{mode}");
            assert_eq!(
                after.iter().position(|i| *i == c[1]),
                Some(to + 1),
                "{mode}"
            );
            assert_eq!(after.len(), 6);
            assert_eq!(q.current().map(|e| e.id), Some(a[0]));
            // Its requester is unchanged.
            assert_eq!(
                q.entries().iter().find(|e| e.id == a[2]).unwrap().requester,
                Some(user(10))
            );
            let _ = b;
        }
    }

    #[tokio::test]
    async fn a_track_moved_to_the_end_joins_the_block_before_it() {
        let (q, _fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let a = push_by(&q, user(10), &["a1", "a2"]);
        let b = push_by(&q, user(20), &["b1"]);
        assert!(q.move_entry(2, 99).is_some());
        assert_eq!(ids(&q), vec![a[0], b[0], a[1]]);
        assert_eq!(q.block_of(a[1]), q.block_of(b[0]));
        assert_eq!(stored_ids(&q), vec![a[0], b[0], a[1]]);
    }

    #[tokio::test]
    async fn round_robin_shuffle_stays_inside_each_block() {
        let (q, _fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        push_by(&q, user(10), &["a1", "a2", "a3", "a4", "a5"]);
        push_by(&q, user(20), &["b1", "b2", "b3", "b4"]);
        push_by(&q, user(30), &["c1", "c2", "c3"]);
        let slots = |q: &GuildQueue| -> Vec<Option<Uuid>> {
            stored_ids(q).iter().map(|id| q.block_of(*id)).collect()
        };
        let remaining = |q: &GuildQueue| -> Vec<Vec<Uuid>> {
            q.blocks()
                .into_iter()
                .map(|b| {
                    let mut r = b.remaining;
                    r.sort();
                    r
                })
                .collect()
        };
        let (stored0, slots0, remaining0) = (stored_ids(&q), slots(&q), remaining(&q));
        let mut changed = false;
        for _ in 0..10 {
            assert_eq!(q.shuffle_upcoming(), 4 + 4 + 3);
            assert_eq!(slots(&q), slots0, "every slot still holds its block's item");
            assert_eq!(remaining(&q), remaining0);
            assert_eq!(stored_ids(&q)[0], stored0[0]);
            changed |= stored_ids(&q) != stored0;
        }
        assert!(changed, "ten shuffles left the order alone");
    }

    #[tokio::test]
    async fn switching_mode_keeps_storage_and_the_current_track() {
        let (q, fake) = queue();
        let a = push_by(&q, user(10), &["a1", "a2", "a3"]);
        let b = push_by(&q, user(20), &["b1"]);
        q.settled().await;
        let stored = stored_ids(&q);
        fake.clear_calls();
        q.set_mode(PlayMode::RoundRobin);
        q.settled().await;
        assert_eq!(q.mode(), PlayMode::RoundRobin);
        assert_eq!(stored_ids(&q), stored);
        assert_eq!(q.current().map(|e| e.id), Some(a[0]));
        // Play-order [1] went from a2 to b1: the player is re-prepared.
        assert_eq!(
            fake.calls(),
            vec![FakeCall::ForgetPrepared, FakeCall::Prepare { id: b[0] }]
        );
        fake.clear_calls();
        q.set_mode(PlayMode::RoundRobin);
        q.settled().await;
        assert!(fake.calls().is_empty());
        q.set_mode(PlayMode::Linear);
        q.settled().await;
        assert_eq!(stored_ids(&q), stored);
        assert_eq!(
            fake.calls(),
            vec![FakeCall::ForgetPrepared, FakeCall::Prepare { id: a[1] }]
        );
    }

    #[tokio::test]
    async fn switching_mode_with_the_same_next_track_sends_nothing() {
        let (q, fake) = queue();
        push_by(&q, user(10), &["a1", "a2"]);
        q.settled().await;
        fake.clear_calls();
        q.set_mode(PlayMode::RoundRobin);
        q.settled().await;
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn skip_and_remove_ranges_clamp_in_round_robin() {
        let (q, _fake, [a, ..]) = worked_example();
        assert_eq!(q.drain(1..99), 5);
        assert_eq!(ids(&q), vec![a[0]]);
        let (q, _fake, _) = worked_example();
        assert!(q.remove_at(99).is_none());
        assert_eq!(q.len(), 6);
        assert_eq!(q.drain(40..99), 0);
    }

    #[tokio::test]
    async fn remove_at_and_remove_by_id_use_play_order() {
        let (q, _fake, [a, b, c]) = worked_example();
        // Play order a1 b1 c1 a2 c2 a3: index 3 is a2.
        assert_eq!(q.remove_at(3).map(|e| e.id), Some(a[1]));
        assert_eq!(ids(&q), vec![a[0], b[0], c[0], a[2], c[1]]);
        assert_eq!(
            q.remove_by_id(c[1]).map(|(e, at)| (e.id, at)),
            Some((c[1], 4))
        );
        assert_eq!(ids(&q), vec![a[0], b[0], c[0], a[2]]);
    }

    #[tokio::test]
    async fn a_skipped_current_hands_over_to_the_first_of_the_play_order() {
        let (q, fake, [a, b, c]) = worked_example();
        q.settled().await;
        fake.clear_calls();
        assert_eq!(q.skip_current(None).map(|e| e.id), Some(a[0]));
        q.settled().await;
        assert_eq!(q.current().map(|e| e.id), Some(b[0]));
        // b1 was prepared, so it plays as it is; c1 is next.
        assert_eq!(play_of(&fake.calls()), vec![b[0]]);
        assert_eq!(ids(&q), vec![b[0], c[0], a[1], c[1], a[2]]);
        assert_eq!(stored_ids(&q)[0], b[0]);
    }

    #[tokio::test]
    async fn an_owner_who_runs_out_then_returns_goes_to_the_end() {
        let (q, fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let a = push_by(&q, user(10), &["a1", "a2"]);
        let b = push_by(&q, user(20), &["b1"]);
        let c = push_by(&q, user(30), &["c1", "c2"]);
        // a1 b1 c1 a2 c2: finish a1 and b1, so c1 is current and B has run out.
        for id in [a[0], b[0]] {
            q.settled().await;
            fake.finish(id, SECS(1));
        }
        q.settled().await;
        assert_eq!(q.current().map(|e| e.id), Some(c[0]));
        let b2 = push_by(&q, user(20), &["b2"]);
        // B took its turn and left, so it queues behind A and C's round.
        assert_eq!(ids(&q), vec![c[0], b2[0], a[1], c[1]]);
    }

    // ---- pending entries and reservations ----

    fn has_prepare(calls: &[FakeCall]) -> bool {
        calls.iter().any(|c| matches!(c, FakeCall::Prepare { .. }))
    }

    #[tokio::test]
    async fn a_reservation_holds_its_place_and_fill_keeps_the_id() {
        let (q, _fake) = queue();
        let v = push(&q, &["a", "b"]);
        let back = q.reserve(user(1), "back".into(), Place::Back);
        let next = q.reserve(user(1), "next".into(), Place::Next);
        assert_eq!(ids(&q), vec![v[0], next.id(), v[1], back.id()]);
        assert_ne!(back.block(), next.block());
        assert!(q.fill(back.id(), entry("c")).is_some());
        assert_eq!(ids(&q), vec![v[0], next.id(), v[1], back.id()]);
        let filled = &q.entries()[3];
        assert_eq!((filled.title(), filled.pending), (Some("c"), false));
        assert_eq!(q.block_of(back.id()), Some(back.block()));
    }

    /// A listening queue with one ready track playing.
    async fn playing_one() -> (Arc<GuildQueue>, Arc<FakePlayer>, Arc<Heard>, Uuid) {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a"]);
        q.settled().await;
        (q, fake, heard, v[0])
    }

    #[tokio::test]
    async fn a_list_reserves_one_block_of_pending_places_in_order() {
        let (q, fake) = queue();
        let rs = q.reserve_many(
            user(1),
            "3 tracks".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        q.settled().await;
        assert_eq!(q.len(), 3);
        let entries = q.entries();
        assert!(entries.iter().all(|e| e.pending));
        let titles: Vec<_> = entries
            .iter()
            .map(|e| e.meta.as_ref().and_then(|m| m.title.clone()).unwrap())
            .collect();
        assert_eq!(titles, ["a", "b", "c"]);
        assert_eq!(q.blocks().len(), 1);
        assert_eq!(q.blocks()[0].label, "3 tracks");
        assert!(rs.iter().all(|r| r.block() == rs[0].block()));
        assert!(rs.iter().all(|r| r.at() == Place::Back));
        assert_eq!(rs.iter().map(Reservation::id).collect::<Vec<_>>(), ids(&q));
        assert!(play_of(&fake.calls()).is_empty());
    }

    #[tokio::test]
    async fn a_next_list_lands_after_the_current_entry_in_list_order() {
        let (q, _fake) = queue();
        let queued = push(&q, &["cur", "b1", "b2"]);
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Next,
        );
        q.settled().await;
        let mut want = vec![queued[0]];
        want.extend(rs.iter().map(Reservation::id));
        want.extend(&queued[1..]);
        assert_eq!(ids(&q), want);
        assert!(rs.iter().all(|r| r.at() == Place::Next));
        assert!(rs.iter().all(|r| r.block() == rs[0].block()));
    }

    #[tokio::test]
    async fn a_next_list_in_round_robin_goes_before_its_owners_lane() {
        let (q, _fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let cur = push_by(&q, user(1), &["cur"]);
        let mine = push_by(&q, user(2), &["m"]);
        let other = push_by(&q, user(1), &["o"]);
        let rs = q.reserve_many(
            user(2),
            "list".into(),
            vec!["a".into(), "b".into()],
            Place::Next,
        );
        q.settled().await;
        let got = ids(&q);
        assert_eq!(got[0], cur[0], "after nothing but the current entry");
        let list: Vec<_> = rs.iter().map(Reservation::id).collect();
        let pos = |id: Uuid| got.iter().position(|i| *i == id).unwrap();
        // Round robin takes turns between owners, so the list is not
        // contiguous; it keeps its own order and goes before the owner's lane.
        assert!(pos(list[0]) < pos(list[1]), "in list order");
        assert!(pos(list[1]) < pos(mine[0]), "in front of the owner's lane");
        assert!(pos(cur[0]) < pos(list[0]));
        assert!(got.contains(&other[0]));
    }

    #[tokio::test]
    async fn a_next_list_into_an_empty_queue_is_the_current_entry() {
        let (q, _fake) = queue();
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into()],
            Place::Next,
        );
        q.settled().await;
        assert_eq!(ids(&q), rs.iter().map(Reservation::id).collect::<Vec<_>>());
        assert_eq!(q.len(), 2);
    }

    #[tokio::test]
    async fn a_next_list_goes_after_a_current_entry_someone_else_owns() {
        let (q, _fake) = queue();
        let queued = push_by(&q, user(2), &["cur", "x"]);
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into()],
            Place::Next,
        );
        q.settled().await;
        let mut want = vec![queued[0]];
        want.extend(rs.iter().map(Reservation::id));
        want.push(queued[1]);
        assert_eq!(ids(&q), want, "ahead of x, behind the current entry");
    }

    #[tokio::test]
    async fn an_ended_track_says_who_skipped_it() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let v = push(&q, &["a", "b", "c"]);
        q.settled().await;
        q.skip_current(Some(UserId::new(7)));
        q.settled().await;
        q.skip_current(None);
        q.settled().await;
        fake.finish(v[2], SECS(9));
        q.settled().await;
        let heard = heard.list.lock().unwrap();
        let by: Vec<_> = heard.iter().map(|e| (e.entry.id, e.skipped_by)).collect();
        assert_eq!(
            by,
            [(v[0], Some(UserId::new(7))), (v[1], None), (v[2], None)]
        );
    }

    /// Only the place an idle queue waits for starts as soon as it is filled.
    #[tokio::test]
    async fn a_place_starts_now_only_when_nothing_plays_and_it_is_first() {
        let (q, _fake) = queue();
        let first = q.reserve(user(1), "first".into(), Place::Back);
        let second = q.reserve(user(1), "second".into(), Place::Back);
        assert!(first.starts_now());
        assert!(!second.starts_now());
        drop(first);
        assert!(second.starts_now(), "it is first now");

        let (q, _fake) = queue();
        push(&q, &["playing"]);
        for at in [Place::Back, Place::Next] {
            assert!(!q.reserve(user(1), "later".into(), at).starts_now());
        }
    }

    /// What a list load asks for first: what plays first, whatever the list
    /// says.
    #[tokio::test]
    async fn pending_places_come_in_the_order_they_play() {
        let (q, _fake) = queue();
        push(&q, &["playing"]);
        let theirs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        let mine = q.reserve(user(2), "mine".into(), Place::Back);
        let ids: Vec<Uuid> = theirs.iter().map(Reservation::id).collect();
        assert_eq!(
            q.pending(),
            [(1, ids[0]), (2, ids[1]), (3, ids[2]), (4, mine.id())]
        );
        q.set_mode(PlayMode::RoundRobin);
        let order: Vec<Uuid> = q.pending().into_iter().map(|(_, id)| id).collect();
        assert_eq!(
            order.iter().position(|id| *id == mine.id()).unwrap(),
            1,
            "round robin gives the second person the second turn: {order:?}"
        );
        // A filled place is not waited for.
        let song = crate::music::queue::new_track(
            PlaySource::url("https://example.invalid/a"),
            None,
            None,
        );
        assert!(q.fill(ids[0], song.into_new_entry()).is_some());
        assert!(q.pending().iter().all(|(_, id)| *id != ids[0]));
    }

    /// The way a song was matched has to survive the fill, or its end cannot
    /// be counted.
    #[tokio::test]
    async fn a_filled_place_keeps_what_its_track_was_matched_by() {
        let (q, _fake) = queue();
        let r = q.reserve(user(1), "a song".into(), Place::Back);
        let how = crack_testing::Matched {
            via: crack_metrics::MatchVia::Ytdlp,
            grade: crack_metrics::MatchGrade::Guess,
        };
        let track = crate::music::queue::new_track(
            PlaySource::url("https://example.invalid/a"),
            None,
            None,
        )
        .matched(how);
        assert!(q.fill(r.id(), track.into_new_entry()).is_some());
        let entry = q.current().unwrap();
        assert_eq!(entry.id, r.id());
        assert_eq!(entry.matched, Some(how));
    }

    #[tokio::test]
    async fn a_next_list_is_owned_by_the_owner_given() {
        let (q, _fake) = queue();
        push(&q, &["cur", "x"]);
        let _rs = q.reserve_many(
            user(4),
            "list".into(),
            vec!["a".into(), "b".into()],
            Place::Next,
        );
        let blocks = q.blocks();
        let block = blocks.iter().find(|b| b.label == "list").unwrap();
        assert_eq!(block.owner, user(4));
        assert_ne!(block.owner, Requester::Auto);
    }

    #[tokio::test]
    async fn a_list_plays_its_first_filled_place_and_never_a_pending_one() {
        let (q, fake) = queue();
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        assert!(q.fill(rs[0].id(), entry("a")).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![rs[0].id()]);
        assert!(q.skip_current(None).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![rs[0].id()]);
    }

    #[tokio::test]
    async fn dropping_every_reservation_leaves_no_entry_and_no_block() {
        let (q, _fake) = queue();
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into()],
            Place::Back,
        );
        drop(rs);
        q.settled().await;
        assert_eq!(q.len(), 0);
        assert!(q.blocks().is_empty());
    }

    #[tokio::test]
    async fn round_robin_plays_another_owners_ready_track_while_a_list_loads() {
        let (q, fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let _rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into()],
            Place::Back,
        );
        let x = push_by(&q, user(2), &["x"]);
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), x);
    }

    #[tokio::test]
    async fn a_list_reserved_behind_a_track_goes_after_it() {
        let (q, _fake) = queue();
        let ready = push(&q, &["first"]);
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        q.settled().await;
        let mut want = ready;
        want.extend(rs.iter().map(Reservation::id));
        assert_eq!(ids(&q), want);
        let pending: Vec<_> = q.entries().iter().map(|e| e.pending).collect();
        assert_eq!(pending, [false, true, true, true]);
    }

    #[tokio::test]
    async fn a_list_keeps_its_block_when_one_place_is_dropped_and_another_filled() {
        let (q, _fake) = queue();
        let mut rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        let c = rs.pop().unwrap();
        let b = rs.pop().unwrap();
        drop(b);
        assert!(q.fill(c.id(), entry("c")).is_some());
        q.settled().await;
        assert_eq!(q.blocks().len(), 1);
        let state: Vec<_> = q.entries().iter().map(|e| (e.id, e.pending)).collect();
        // A block plays in its own order: the filled place stays behind the
        // pending one before it, and nothing plays.
        assert_eq!(state, [(rs[0].id(), true), (c.id(), false)]);
    }

    #[tokio::test]
    async fn a_later_place_of_a_list_does_not_play_before_an_earlier_loading_one() {
        let (q, fake) = queue();
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        assert!(q.fill(rs[2].id(), entry("c")).is_some());
        q.settled().await;
        assert!(play_of(&fake.calls()).is_empty());
        assert!(q.fill(rs[0].id(), entry("a")).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![rs[0].id()]);
        assert!(q.skip_current(None).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![rs[0].id()]);
        assert!(
            q.current().is_some_and(|e| e.pending),
            "nothing is playing while c is held"
        );
        assert!(q.fill(rs[1].id(), entry("b")).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![rs[0].id(), rs[1].id()]);
        assert!(q.skip_current(None).is_some());
        q.settled().await;
        assert_eq!(
            play_of(&fake.calls()),
            vec![rs[0].id(), rs[1].id(), rs[2].id()]
        );
    }

    #[tokio::test]
    async fn an_untouched_list_still_plays_in_list_order() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, fake) = queue();
            q.set_mode(mode);
            let rs = q.reserve_many(
                user(1),
                "list".into(),
                vec!["a".into(), "b".into(), "c".into()],
                Place::Back,
            );
            assert!(q.fill(rs[2].id(), entry("c")).is_some());
            assert!(q.fill(rs[1].id(), entry("b")).is_some());
            q.settled().await;
            assert!(play_of(&fake.calls()).is_empty(), "{mode:?}");
            assert!(q.fill(rs[0].id(), entry("a")).is_some());
            q.settled().await;
            assert!(q.skip_current(None).is_some());
            q.settled().await;
            assert!(q.skip_current(None).is_some());
            q.settled().await;
            let ids: Vec<_> = rs.iter().map(Reservation::id).collect();
            assert_eq!(play_of(&fake.calls()), ids, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_shuffled_loading_list_plays_what_is_ready() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, fake) = queue();
            q.set_mode(mode);
            let rs = q.reserve_many(
                user(1),
                "list".into(),
                vec!["a".into(), "b".into(), "c".into()],
                Place::Back,
            );
            assert!(q.fill(rs[1].id(), entry("b")).is_some());
            q.settled().await;
            assert!(play_of(&fake.calls()).is_empty(), "{mode:?}: in list order");
            // Shuffle until a pending place precedes b.
            for _ in 0..200 {
                q.shuffle_upcoming();
                let order: Vec<_> = q.entries().iter().map(|e| e.id).collect();
                if order.iter().position(|i| *i == rs[2].id())
                    < order.iter().position(|i| *i == rs[1].id())
                {
                    break;
                }
            }
            q.settled().await;
            assert_eq!(play_of(&fake.calls()), vec![rs[1].id()], "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_moved_place_frees_its_list_from_list_order() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, fake) = queue();
            q.set_mode(mode);
            let rs = q.reserve_many(
                user(1),
                "list".into(),
                vec!["a".into(), "b".into(), "c".into()],
                Place::Back,
            );
            assert!(q.fill(rs[1].id(), entry("b")).is_some());
            q.settled().await;
            assert!(play_of(&fake.calls()).is_empty(), "{mode:?}");
            // c goes in front of b.
            assert!(q.move_entry(2, 1).is_some());
            q.settled().await;
            assert_eq!(play_of(&fake.calls()), vec![rs[1].id()], "{mode:?}");
        }
    }

    #[tokio::test]
    async fn removing_a_place_keeps_list_order() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, fake) = queue();
            q.set_mode(mode);
            let rs = q.reserve_many(
                user(1),
                "list".into(),
                vec!["a".into(), "b".into(), "c".into()],
                Place::Back,
            );
            assert!(q.fill(rs[2].id(), entry("c")).is_some());
            assert!(q.remove_by_id(rs[1].id()).is_some());
            q.settled().await;
            assert!(play_of(&fake.calls()).is_empty(), "{mode:?}: c waits for a");
            assert!(q.fill(rs[0].id(), entry("a")).is_some());
            q.settled().await;
            assert_eq!(play_of(&fake.calls()), vec![rs[0].id()], "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_held_ready_track_plays_when_the_loading_one_before_it_fails() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let mut rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        let c = rs.pop().unwrap();
        let b = rs.pop().unwrap();
        let a = rs.pop().unwrap();
        assert!(q.fill(a.id(), entry("a")).is_some());
        assert!(q.fill(c.id(), entry("c")).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![a.id()]);
        fake.finish(a.id(), SECS(1));
        q.settled().await;
        // [b pending, c ready]: c is held behind b.
        assert_eq!(play_of(&fake.calls()), vec![a.id()]);
        assert!(q.current().is_some_and(|e| e.pending), "nothing is playing");
        assert_eq!(heard.ran_dry(), 0, "no end of queue is announced");
        assert_eq!(heard.ended().len(), 1, "only a's end");
        drop(b);
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![a.id(), c.id()]);
        assert_eq!(heard.ran_dry(), 0);
    }

    #[tokio::test]
    async fn a_list_with_a_given_up_place_plays_on() {
        let (q, fake) = queue();
        let mut rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Place::Back,
        );
        let c = rs.pop().unwrap();
        let b = rs.pop().unwrap();
        assert!(q.fill(b.id(), entry("b")).is_some());
        assert!(q.fill(c.id(), entry("c")).is_some());
        q.settled().await;
        assert!(play_of(&fake.calls()).is_empty());
        drop(rs);
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![b.id()]);
    }

    #[tokio::test]
    async fn another_blocks_ready_track_still_plays_past_a_loading_list() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, fake) = queue();
            q.set_mode(mode);
            let _rs = q.reserve_many(
                user(1),
                "list".into(),
                vec!["a".into(), "b".into()],
                Place::Back,
            );
            let x = push_by(&q, user(2), &["x"]);
            q.settled().await;
            assert_eq!(play_of(&fake.calls()), x, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn filling_out_of_order_keeps_list_order() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, fake) = queue();
            q.set_mode(mode);
            let rs = q.reserve_many(
                user(1),
                "list".into(),
                vec!["a".into(), "b".into(), "c".into()],
                Place::Back,
            );
            for i in [2, 1, 0] {
                assert!(q.fill(rs[i].id(), entry("t")).is_some());
            }
            q.settled().await;
            for _ in 0..2 {
                assert!(q.skip_current(None).is_some());
                q.settled().await;
            }
            let want: Vec<_> = rs.iter().map(Reservation::id).collect();
            assert_eq!(play_of(&fake.calls()), want, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn is_pending_follows_fill_and_removal() {
        let (q, _fake) = queue();
        let rs = q.reserve_many(
            user(1),
            "list".into(),
            vec!["a".into(), "b".into()],
            Place::Back,
        );
        assert!(q.is_pending(rs[0].id()));
        assert!(q.is_pending(rs[1].id()));
        assert!(q.fill(rs[0].id(), entry("a")).is_some());
        assert!(!q.is_pending(rs[0].id()));
        assert!(q.remove_by_id(rs[1].id()).is_some());
        assert!(!q.is_pending(rs[1].id()));
        assert!(!q.is_pending(Uuid::new_v4()));
    }

    #[tokio::test]
    async fn an_empty_list_reserves_nothing() {
        let (q, _fake) = queue();
        let rs = q.reserve_many(user(1), "none".into(), Vec::new(), Place::Back);
        assert!(rs.is_empty());
        assert_eq!(q.len(), 0);
        assert!(q.blocks().is_empty());
    }

    #[tokio::test]
    async fn a_skip_into_a_failed_load_runs_dry_once() {
        let (q, fake, heard, a) = playing_one().await;
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.skip_current(None).is_some());
        fake.finish(a, SECS(1));
        q.settled().await;
        assert!(q.fail(r.id()));
        q.settled().await;
        let ended = heard.ended();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].left, Left::Loading);
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn a_load_lost_before_the_skipped_track_ends_is_one_end() {
        let (q, fake, heard, a) = playing_one().await;
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.skip_current(None).is_some());
        assert!(q.fail(r.id()));
        fake.finish(a, SECS(1));
        q.settled().await;
        let ended = heard.ended();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].left, Left::Nothing);
        assert_eq!(heard.ran_dry(), 0);
    }

    #[tokio::test]
    async fn a_dropped_reservation_after_the_end_runs_dry_once() {
        let (q, fake, heard, a) = playing_one().await;
        let r = q.reserve(user(1), "x".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert_eq!(heard.ended()[0].left, Left::Loading);
        drop(r);
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
        let r2 = q.reserve(user(1), "y".into(), Place::Back);
        assert!(q.fail(r2.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn a_failed_load_on_an_idle_queue_is_silent() {
        let (q, _fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.fail(r.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 0);
        assert!(heard.ended().is_empty());
    }

    #[tokio::test]
    async fn a_filled_load_after_the_end_does_not_run_dry() {
        let (q, fake, heard, a) = playing_one().await;
        let r = q.reserve(user(1), "x".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert!(q.fill(r.id(), entry("x")).is_some());
        q.settled().await;
        assert_eq!(heard.ran_dry(), 0);
        fake.finish(r.id(), SECS(1));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 0);
        assert_eq!(heard.ended()[1].left, Left::Nothing);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_track_that_never_ends_stops_holding_the_end_back() {
        let (q, fake, heard, a) = playing_one().await;
        fake.auto_end_on_stop(false);
        let b = push(&q, &["b"])[0];
        q.settled().await;
        assert!(q.skip_current(None).is_some());
        q.settled().await;
        tokio::time::advance(DEPARTING_GRACE + SECS(1)).await;
        fake.finish(b, SECS(1));
        q.settled().await;
        let ended = heard.ended();
        assert_eq!(ended.last().unwrap().entry.id, b);
        assert_eq!(ended.last().unwrap().left, Left::Nothing);
        let _ = a;
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_load_after_a_stale_stop_runs_dry() {
        let (q, fake, heard, _a) = playing_one().await;
        fake.auto_end_on_stop(false);
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.skip_current(None).is_some());
        q.settled().await;
        tokio::time::advance(DEPARTING_GRACE + SECS(1)).await;
        assert!(q.fail(r.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn a_pause_during_loading_holds_the_track() {
        let (q, fake, _heard, a) = playing_one().await;
        let r = q.reserve(user(1), "x".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert!(q.set_paused(true));
        assert!(q.fill(r.id(), entry("x")).is_some());
        q.settled().await;
        let calls = fake.calls();
        let at = calls
            .iter()
            .position(|c| matches!(c, FakeCall::Play { id, .. } if *id == r.id()))
            .expect("the filled entry played");
        assert!(matches!(calls[at + 1], FakeCall::Pause), "{calls:?}");
        assert!(q.paused());
        // The arming is spent: a later track is not held.
        assert!(!q.st().hold);
    }

    #[tokio::test]
    async fn a_resume_during_loading_lets_it_play() {
        let (q, fake, _heard, a) = playing_one().await;
        let r = q.reserve(user(1), "x".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert!(q.set_paused(true));
        assert!(q.set_paused(false));
        assert!(q.fill(r.id(), entry("x")).is_some());
        q.settled().await;
        assert!(!fake.calls().iter().any(|c| matches!(c, FakeCall::Pause)));
        assert!(!q.paused());
    }

    #[tokio::test]
    async fn a_pause_on_an_empty_queue_is_refused() {
        let (q, _fake) = queue();
        assert!(!q.set_paused(true));
        assert!(!q.st().hold);
    }

    #[tokio::test]
    async fn removing_the_last_loading_entry_runs_dry() {
        let (q, fake, heard, a) = playing_one().await;
        let _r = q.reserve(user(1), "x".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert!(q.remove_at(0).is_some());
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn a_reservation_made_after_a_skip_then_lost_runs_dry_once() {
        let (q, fake, heard, a) = playing_one().await;
        fake.auto_end_on_stop(false);
        assert!(q.skip_current(None).is_some());
        let r = q.reserve(user(1), "x".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert_eq!(heard.ended()[0].left, Left::Loading);
        assert!(q.fail(r.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn a_second_reservation_after_a_suppressed_run_dry_runs_dry_once() {
        let (q, fake, heard, a) = playing_one().await;
        fake.auto_end_on_stop(false);
        let r1 = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.skip_current(None).is_some());
        assert!(q.fail(r1.id()));
        let r2 = q.reserve(user(1), "y".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert_eq!(heard.ended()[0].left, Left::Loading);
        assert_eq!(heard.ran_dry(), 0);
        assert!(q.fail(r2.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn a_reservation_made_before_the_handler_ran_dry_is_still_owed_the_end() {
        let (q, fake, heard, a) = playing_one().await;
        let r1 = q.reserve(user(1), "x".into(), Place::Back);
        fake.finish(a, SECS(1));
        q.settled().await;
        assert!(q.fail(r1.id()));
        // The listener has not reached `ran_dry` yet: a retry is reserved.
        let r2 = q.reserve(user(1), "y".into(), Place::Back);
        // What the handler's `ran_dry` asks first: it is not the end yet,
        // and the end is owed to the retry.
        assert_eq!(q.owe_end(), Owed::Marked);
        assert!(q.fail(r2.id()));
        q.settled().await;
        assert_eq!(q.owe_end(), Owed::Empty);
        // One announcement for the first load, one for the retry.
        assert_eq!(heard.ran_dry(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_end_after_the_queue_ran_dry_is_not_a_second_end() {
        let (q, fake, heard, a) = playing_one().await;
        fake.auto_end_on_stop(false);
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.skip_current(None).is_some());
        q.settled().await;
        tokio::time::advance(DEPARTING_GRACE + SECS(1)).await;
        assert!(q.fail(r.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
        fake.finish(a, SECS(1));
        q.settled().await;
        let lefts: Vec<Left> = heard.ended().iter().map(|e| e.left).collect();
        assert_eq!(lefts, vec![Left::Departing]);
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn an_end_is_reported_again_after_something_played() {
        let (q, fake, heard, a) = playing_one().await;
        fake.finish(a, SECS(1));
        q.settled().await;
        let b = push(&q, &["b"])[0];
        q.settled().await;
        fake.finish(b, SECS(1));
        q.settled().await;
        let lefts: Vec<Left> = heard.ended().iter().map(|e| e.left).collect();
        assert_eq!(lefts, vec![Left::Nothing, Left::Nothing]);
    }

    #[tokio::test]
    async fn a_deferred_end_is_still_owed() {
        let (q, fake, heard, a) = playing_one().await;
        fake.finish(a, SECS(1));
        q.settled().await;
        assert_eq!(heard.ended()[0].left, Left::Nothing);
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert_eq!(q.owe_end(), Owed::Marked);
        assert!(q.fail(r.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn a_stop_then_a_late_end_shows_what_it_showed_before() {
        // `/stop` of the playing track: its `Ended` is the one end, as in
        // v0.54.0, because the track started after any earlier end.
        let (q, fake, heard, a) = playing_one().await;
        fake.auto_end_on_stop(false);
        q.stop_all();
        q.settled().await;
        fake.finish(a, SECS(1));
        q.settled().await;
        let lefts: Vec<Left> = heard.ended().iter().map(|e| e.left).collect();
        assert_eq!(lefts, vec![Left::Nothing]);
        assert_eq!(heard.ran_dry(), 0);
    }

    #[tokio::test]
    async fn two_skipped_tracks_end_the_queue_once() {
        let (q, fake, heard, a) = playing_one().await;
        let b = push(&q, &["b"])[0];
        assert!(q.skip_current(None).is_some());
        assert!(q.skip_current(None).is_some());
        fake.finish(a, SECS(1));
        fake.finish(b, SECS(1));
        q.settled().await;
        let lefts: Vec<Left> = heard.ended().iter().map(|e| e.left).collect();
        assert_eq!(lefts, vec![Left::Departing, Left::Nothing]);
        assert_eq!(heard.ran_dry(), 0);
    }

    #[tokio::test]
    async fn two_skipped_tracks_and_a_lost_load_end_the_queue_once() {
        let (q, fake, heard, a) = playing_one().await;
        let b = push(&q, &["b"])[0];
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.skip_current(None).is_some());
        assert!(q.skip_current(None).is_some());
        assert!(q.fail(r.id()));
        fake.finish(a, SECS(1));
        fake.finish(b, SECS(1));
        q.settled().await;
        let lefts: Vec<Left> = heard.ended().iter().map(|e| e.left).collect();
        assert_eq!(lefts, vec![Left::Departing, Left::Nothing]);
        assert_eq!(heard.ran_dry(), 0);
    }

    #[tokio::test]
    async fn a_place_reserved_after_the_end_then_lost_runs_dry_once() {
        let (q, fake, heard, a) = playing_one().await;
        fake.finish(a, SECS(1));
        q.settled().await;
        assert_eq!(heard.ended()[0].left, Left::Nothing);
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert_eq!(q.owe_end(), Owed::Marked);
        assert!(q.fail(r.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
        let r2 = q.reserve(user(1), "y".into(), Place::Back);
        assert!(q.fail(r2.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
    }

    #[tokio::test]
    async fn owe_end_marks_a_loading_only_queue() {
        let (q, _fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        assert_eq!(q.owe_end(), Owed::Empty);
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert_eq!(q.owe_end(), Owed::Marked);
        assert!(q.fail(r.id()));
        q.settled().await;
        assert_eq!(heard.ran_dry(), 1);
        push(&q, &["a"]);
        q.settled().await;
        assert_eq!(q.owe_end(), Owed::Playing);
    }

    #[tokio::test]
    async fn a_pending_front_plays_nothing_until_filled() {
        let (q, fake) = queue();
        let r = q.reserve(user(1), "x".into(), Place::Back);
        q.settled().await;
        assert!(fake.calls().is_empty());
        assert!(q.playback().await.is_none());
        assert!(q.set_paused(true), "armed");
        assert!(q.set_paused(false));
        assert!(q.fill(r.id(), entry("x")).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![r.id()]);
        assert_eq!(q.current().map(|e| e.id), Some(r.id()));
    }

    #[tokio::test]
    async fn a_ready_track_plays_ahead_of_a_pending_front() {
        let (q, fake) = queue();
        let p = q.reserve(user(1), "p".into(), Place::Back);
        let r = push(&q, &["r"])[0];
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![r]);
        assert_eq!(ids(&q), vec![r, p.id()]);
        assert!(!has_prepare(&fake.calls()));
        assert!(q.fill(p.id(), entry("p")).is_some());
        q.settled().await;
        assert!(fake.calls().contains(&FakeCall::Prepare { id: p.id() }));
    }

    #[tokio::test]
    async fn a_pending_next_is_not_prepared() {
        let (q, fake) = queue();
        let v = push(&q, &["a"]);
        let p = q.reserve(user(1), "p".into(), Place::Back);
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![v[0]]);
        assert!(!has_prepare(&fake.calls()));
        assert!(q.fill(p.id(), entry("p")).is_some());
        q.settled().await;
        assert!(fake.calls().contains(&FakeCall::Prepare { id: p.id() }));
    }

    #[tokio::test]
    async fn a_ready_track_behind_a_pending_next_plays_first_in_both_modes() {
        for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
            let (q, fake) = queue();
            q.set_mode(mode);
            let a = push_by(&q, user(1), &["a"])[0];
            let p = q.reserve(user(1), "p".into(), Place::Back);
            let c = push_by(&q, user(1), &["c"])[0];
            q.settled().await;
            assert!(
                fake.calls().contains(&FakeCall::Prepare { id: c }),
                "{mode}"
            );
            fake.clear_calls();
            fake.finish(a, SECS(1));
            q.settled().await;
            assert_eq!(play_of(&fake.calls()), vec![c], "{mode}");
            assert_eq!(ids(&q), vec![c, p.id()], "{mode}");
        }
    }

    #[tokio::test]
    async fn removing_a_pending_current_announces_nothing() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert_eq!(q.remove_at(0).map(|e| e.id), Some(r.id()));
        q.settled().await;
        assert!(q.is_empty());
        assert!(heard.ended().is_empty());
        assert!(fake.calls().is_empty());
        assert!(q.st().departing.is_empty());
    }

    #[tokio::test]
    async fn stopping_a_pending_current_announces_nothing() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let r = q.reserve(user(1), "y".into(), Place::Back);
        assert_eq!(q.stop_all(), 1);
        drop(r);
        q.settled().await;
        assert!(heard.ended().is_empty() && fake.calls().is_empty());
        assert!(q.st().departing.is_empty() && q.st().skipped.is_empty());
    }

    #[tokio::test]
    async fn a_filled_place_keeps_its_standing() {
        let (q, _fake) = queue();
        push(&q, &["a"]);
        let held = Held {
            asked: Some(QueryType::Keywords("words".into())),
            ..Held::from("words")
        };
        let r = q.reserve(user(1), held, Place::Back);
        assert!(matches!(
            q.st().entries[1].asked,
            Some(QueryType::Keywords(_))
        ));
        q.st().entries[1].entry.standing = Standing::Bought;
        // The track that was found says `Own` of itself.
        assert!(q.fill(r.id(), entry("found")).is_some());
        assert_eq!(q.entries()[1].standing, Standing::Bought);
        assert!(q.st().entries[1].asked.is_none(), "nothing left to look up");
    }

    #[test]
    fn a_new_entry_is_its_users_or_nobodys() {
        let standing = |who| QueueEntry::new(Uuid::new_v4(), None, who).standing;
        assert_eq!(standing(Some(user(7))), Standing::Own);
        assert_eq!(standing(Some(Requester::Auto)), Standing::House);
        assert_eq!(standing(None), Standing::House);
    }

    #[tokio::test]
    async fn fill_after_removal_is_false_and_adds_nothing() {
        let (q, fake) = queue();
        // removed by id
        let r = q.reserve(user(1), "a".into(), Place::Back);
        assert!(q.remove_by_id(r.id()).is_some());
        assert!(q.fill(r.id(), entry("a")).is_none());
        // emptied by stop_all
        let r = q.reserve(user(1), "b".into(), Place::Back);
        q.stop_all();
        assert!(q.fill(r.id(), entry("b")).is_none());
        // skipped as the current entry
        let r = q.reserve(user(1), "c".into(), Place::Back);
        q.remove_at(0);
        assert!(q.fill(r.id(), entry("c")).is_none());
        // removed behind a playing track
        let v = push(&q, &["d"]);
        let r = q.reserve(user(1), "e".into(), Place::Back);
        q.remove_at(1);
        assert!(q.fill(r.id(), entry("e")).is_none());
        q.settled().await;
        assert_eq!(ids(&q), v);
        assert_eq!(play_of(&fake.calls()), v);
        assert!(q.st().departing.is_empty());
    }

    #[tokio::test]
    async fn dropping_an_unfilled_reservation_removes_it() {
        let (q, fake) = queue();
        let v = push(&q, &["a"]);
        let r = q.reserve(user(1), "p".into(), Place::Back);
        assert_eq!(q.len(), 2);
        drop(r);
        q.settled().await;
        assert_eq!(ids(&q), v);
        assert!(q.blocks().iter().all(|b| b.label != "p"));
        assert!(!has_prepare(&fake.calls()));
    }

    #[tokio::test]
    async fn dropping_a_filled_one_does_not() {
        let (q, _fake) = queue();
        let r = q.reserve(user(1), "p".into(), Place::Back);
        let id = r.id();
        assert!(q.fill(id, entry("p")).is_some());
        drop(r);
        assert_eq!(ids(&q), vec![id]);
    }

    #[tokio::test]
    async fn fail_removes_and_drops_the_empty_block() {
        let (q, _fake) = queue();
        let v = push(&q, &["a"]);
        let r = q.reserve(user(1), "p".into(), Place::Back);
        assert_eq!(q.blocks().len(), 2);
        assert!(q.fail(r.id()));
        assert_eq!(ids(&q), v);
        assert_eq!(q.blocks().len(), 1);
        assert!(!q.fail(r.id()));
        assert!(!q.fail(v[0]), "a ready entry is not failed");
        assert_eq!(ids(&q), v);
    }

    #[tokio::test]
    async fn skipping_a_pending_front_refuses_and_keeps_the_place() {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let r = q.reserve(user(1), "x".into(), Place::Back);
        assert!(q.skip_current(None).is_none());
        q.settled().await;
        assert_eq!(ids(&q), vec![r.id()]);
        assert!(heard.ended().is_empty() && fake.calls().is_empty());
        assert!(q.st().departing.is_empty() && q.st().skipped.is_empty());
        // The place is still there to fill.
        assert!(q.fill(r.id(), entry("x")).is_some());
        q.settled().await;
        assert_eq!(play_of(&fake.calls()), vec![r.id()]);
    }

    #[tokio::test]
    async fn a_reserved_block_is_not_loading_and_is_forgotten_after_fail() {
        let (q, _fake) = queue();
        let r = q.reserve(user(1), "x".into(), Place::Back);
        let blocks = q.blocks();
        assert_eq!(blocks.len(), 1);
        assert!(!blocks[0].loading);
        assert_eq!(blocks[0].id, r.block());
        assert!(q.fail(r.id()));
        assert!(q.blocks().is_empty());
    }

    #[tokio::test]
    async fn dropping_a_reservation_survives_a_poisoned_lock() {
        let (q, _fake) = queue();
        let r = q.reserve(user(1), "x".into(), Place::Back);
        let q2 = q.clone();
        let _ = std::thread::spawn(move || {
            let _held = q2.state.lock().unwrap();
            panic!("poison the queue state");
        })
        .join();
        drop(r);
        assert!(q
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .is_empty());
    }

    #[tokio::test]
    async fn a_pending_entry_is_marked_in_the_view() {
        let (q, _fake) = queue();
        let v = push(&q, &["a"]);
        let r = q.reserve(user(1), "my label".into(), Place::Back);
        let entries = q.entries();
        assert!(!entries[0].pending);
        assert!(entries[1].pending);
        assert_eq!(entries[1].id, r.id());
        assert_eq!(entries[1].title(), Some("my label"));
        assert_eq!(entries[1].duration(), None);
        assert_eq!(entries[1].requester, Some(user(1)));
        assert_eq!(entries[0].id, v[0]);
        let view = q.view().await;
        assert!(view.upcoming()[0].pending);
    }

    #[tokio::test]
    async fn pending_entries_take_turns_in_round_robin() {
        let (q, fake) = queue();
        q.set_mode(PlayMode::RoundRobin);
        let a = push_by(&q, user(10), &["a1", "a2"]);
        let p = q.reserve(user(20), "b".into(), Place::Back);
        let c = push_by(&q, user(10), &["a3"]);
        // B's pending entry holds B's turn between A's tracks.
        assert_eq!(ids(&q), vec![a[0], p.id(), a[1], c[0]]);
        q.settled().await;
        assert!(!fake.calls().contains(&FakeCall::Prepare { id: p.id() }));
        assert!(q.fill(p.id(), entry("b")).is_some());
        q.settled().await;
        assert!(fake.calls().contains(&FakeCall::Prepare { id: p.id() }));
    }

    fn fisher_yates<T, R>(values: &mut [T], rng: R)
    where
        R: rand::Rng + Sized,
    {
        fisher_yates_swaps(values.len(), rng, |a, b| values.swap(a, b));
    }

    #[test]
    fn test_fisher_yates() {
        let mut values = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        fisher_yates(&mut values, &mut rand::rng());
        assert_ne!(values, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn a_panic_message_is_read_from_either_payload() {
        let literal: Box<dyn Any + Send> = Box::new("literal");
        let formatted: Box<dyn Any + Send> = Box::new(String::from("formatted"));
        let neither: Box<dyn Any + Send> = Box::new(7_u8);

        assert_eq!(panic_message(literal.as_ref()), "literal");
        assert_eq!(panic_message(formatted.as_ref()), "formatted");
        assert_eq!(panic_message(neither.as_ref()), "a panic with no message");
    }

    /// Run `body` on a current-thread runtime with a local metrics recorder:
    /// the queue's event task records on this thread too.
    fn measured(body: impl std::future::Future<Output = ()>) -> crack_metrics::testing::Captured {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime");
        crack_metrics::testing::capture(|| rt.block_on(body)).1
    }

    fn first_audio(c: &crack_metrics::testing::Captured, since: &str) -> usize {
        first_audio_times(c, since).len()
    }

    /// The recorded waits, in seconds; exact, as `measured` pauses the clock.
    fn first_audio_times(c: &crack_metrics::testing::Captured, since: &str) -> Vec<f64> {
        c.histogram(crack_metrics::names::FIRST_AUDIO, &[("since", since)])
    }

    #[test]
    fn only_a_track_started_from_an_idle_queue_counts_as_first_audio() {
        let c = measured(async {
            let (q, fake) = queue();
            let v = push(&q, &["a", "b"]);
            q.settled().await;
            fake.playable(v[0]);
            q.settled().await;
            // `b` follows `a`: the queue was not idle, so it is not first audio.
            fake.finish(v[0], SECS(1));
            q.settled().await;
            fake.playable(v[1]);
            q.settled().await;
        });
        assert_eq!(first_audio(&c, "play"), 1);
        assert_eq!(first_audio(&c, "reserve"), 0);
    }

    #[test]
    fn a_reserved_track_is_timed_from_its_place_being_taken() {
        let c = measured(async {
            let (q, fake) = queue();
            let r = q.reserve(user(1), "x".into(), Place::Back);
            q.settled().await;
            assert!(q.fill(r.id(), entry("x")).is_some());
            q.settled().await;
            fake.playable(r.id());
            q.settled().await;
            // A second Playable for the same track is not a second sample.
            fake.playable(r.id());
            q.settled().await;
        });
        assert_eq!(first_audio(&c, "reserve"), 1);
        assert_eq!(first_audio(&c, "play"), 0);
    }

    #[test]
    fn a_track_that_never_became_playable_records_nothing() {
        let c = measured(async {
            let (q, fake) = queue();
            let v = push(&q, &["a"]);
            q.settled().await;
            fake.fail(v[0], "no");
            q.settled().await;
            fake.playable(v[0]);
            q.settled().await;
        });
        assert_eq!(first_audio(&c, "play"), 0);
    }

    #[test]
    fn a_skip_into_a_loading_place_is_timed_from_the_skip() {
        let c = measured(async {
            let (q, fake) = queue();
            let first = q.reserve(user(1), "x".into(), Place::Back);
            let second = q.reserve(user(1), "y".into(), Place::Back);
            assert!(q.fill(first.id(), entry("x")).is_some());
            q.settled().await;
            fake.playable(first.id());
            q.settled().await;
            // Four minutes of music, then a skip into a place still loading.
            tokio::time::advance(SECS(240)).await;
            assert!(q.skip_current(None).is_some());
            q.settled().await;
            tokio::time::advance(SECS(2)).await;
            assert!(q.fill(second.id(), entry("y")).is_some());
            q.settled().await;
            tokio::time::advance(SECS(1)).await;
            fake.playable(second.id());
            q.settled().await;
        });
        assert_eq!(first_audio_times(&c, "reserve"), [0.0, 3.0]);
    }

    #[test]
    fn a_first_track_that_fails_hands_its_wait_to_the_next() {
        let c = measured(async {
            let (q, fake) = queue();
            let v = push(&q, &["a", "b"]);
            q.settled().await;
            tokio::time::advance(SECS(15)).await;
            fake.fail(v[0], "refused");
            q.settled().await;
            tokio::time::advance(SECS(3)).await;
            fake.playable(v[1]);
            q.settled().await;
        });
        assert_eq!(first_audio_times(&c, "play"), [18.0]);
    }

    #[test]
    fn a_first_track_that_fails_into_a_loading_place_keeps_the_wait() {
        let c = measured(async {
            let (q, fake) = queue();
            let first = q.reserve(user(1), "x".into(), Place::Back);
            let second = q.reserve(user(1), "y".into(), Place::Back);
            assert!(q.fill(first.id(), entry("x")).is_some());
            q.settled().await;
            tokio::time::advance(SECS(15)).await;
            fake.fail(first.id(), "refused");
            q.settled().await;
            tokio::time::advance(SECS(3)).await;
            assert!(q.fill(second.id(), entry("y")).is_some());
            q.settled().await;
            fake.playable(second.id());
            q.settled().await;
        });
        assert_eq!(first_audio_times(&c, "reserve"), [18.0]);
    }

    #[test]
    fn a_track_that_starts_paused_records_nothing() {
        let c = measured(async {
            let (q, fake) = queue();
            let r = q.reserve(user(1), "x".into(), Place::Back);
            assert!(q.set_paused(true));
            assert!(q.fill(r.id(), entry("x")).is_some());
            q.settled().await;
            tokio::time::advance(SECS(600)).await;
            assert!(q.set_paused(false));
            fake.playable(r.id());
            q.settled().await;
        });
        assert_eq!(first_audio(&c, "reserve"), 0);
    }

    #[test]
    fn a_track_paused_before_it_is_playable_records_nothing() {
        let c = measured(async {
            let (q, fake) = queue();
            let v = push(&q, &["a"]);
            q.settled().await;
            assert!(q.set_paused(true));
            tokio::time::advance(SECS(600)).await;
            assert!(q.set_paused(false));
            fake.playable(v[0]);
            q.settled().await;
        });
        assert_eq!(first_audio(&c, "play"), 0);
    }

    // ---- the clock, and a place to start ----

    fn entry_at(title: &str, at: u64) -> NewEntry {
        let mut new = entry(title);
        new.entry.start_at = Some(SECS(at));
        new
    }

    fn push_at(q: &GuildQueue, title: &str, at: u64) -> Uuid {
        let new = vec![entry_at(title, at)];
        q.push_back(NewBlock::of(&new), new).1[0].id
    }

    /// Every `Play`: the id and where it was to start.
    fn starts(fake: &FakePlayer) -> Vec<(Uuid, Option<Duration>)> {
        fake.calls()
            .iter()
            .filter_map(|c| match c {
                FakeCall::Play { id, start_at, .. } => Some((*id, *start_at)),
                _ => None,
            })
            .collect()
    }

    fn at(q: &GuildQueue) -> u64 {
        q.position().expect("something is current").1.as_secs()
    }

    async fn pass(q: &GuildQueue, secs: u64) {
        q.settled().await;
        tokio::time::advance(SECS(secs)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_runs_from_playable_and_stops_while_paused() {
        let (q, fake) = queue();
        assert_eq!(q.position(), None);
        let id = push(&q, &["a"])[0];
        pass(&q, 30).await;
        assert_eq!(q.position(), Some((id, SECS(0))), "not playable yet");
        fake.playable(id);
        pass(&q, 40).await;
        assert_eq!(at(&q), 40);
        assert!(q.set_paused(true));
        pass(&q, 3600).await;
        assert_eq!(at(&q), 40);
        // A player says `Playable` again after some seeks: still paused.
        fake.playable(id);
        pass(&q, 10).await;
        assert_eq!(at(&q), 40);
        assert!(q.set_paused(false));
        pass(&q, 5).await;
        fake.playable(id);
        pass(&q, 5).await;
        assert_eq!(at(&q), 50);
        pass(&q, 1000).await;
        assert_eq!(at(&q), 200, "never past the end");
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_before_playable_does_not_start_the_clock() {
        let (q, fake) = queue();
        let id = push(&q, &["a"])[0];
        assert!(q.set_paused(true));
        assert!(q.set_paused(false));
        pass(&q, 20).await;
        assert_eq!(at(&q), 0);
        fake.playable(id);
        pass(&q, 2).await;
        assert_eq!(at(&q), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_is_set_by_a_seek_that_succeeded() {
        let (q, fake) = queue();
        let id = push(&q, &["a"])[0];
        fake.playable(id);
        pass(&q, 10).await;
        assert_eq!(q.seek(id, SECS(90), None).await, SeekOutcome::Done);
        pass(&q, 5).await;
        assert_eq!(at(&q), 95);
        fake.set_seek_result(Err(TrackGone("no".into())));
        assert_eq!(q.seek(id, SECS(10), None).await, SeekOutcome::Failed);
        assert_eq!(at(&q), 95);
        fake.set_seek_result(Ok(()));
        assert!(q.set_paused(true));
        assert_eq!(q.seek(id, SECS(20), None).await, SeekOutcome::Done);
        pass(&q, 7).await;
        assert_eq!(at(&q), 20);
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_wraps_on_repeat() {
        let (q, fake) = queue();
        let id = push(&q, &["a"])[0];
        fake.playable(id);
        q.settled().await;
        assert!(q.set_looping(true));
        pass(&q, 450).await;
        assert_eq!(at(&q), 50);
        assert!(q.set_looping(false));
        pass(&q, 10).await;
        assert_eq!(at(&q), 60);
    }

    #[tokio::test(start_paused = true)]
    async fn a_frozen_list_stops_its_clock_for_good() {
        let (q, fake) = queue();
        let id = push(&q, &["a"])[0];
        fake.playable(id);
        pass(&q, 25).await;
        let _ = q.freeze(&Actor::bot(BotReason::Autopause), None);
        pass(&q, 60).await;
        assert_eq!(q.position(), Some((id, SECS(25))));
        q.set_paused(true);
        q.set_paused(false);
        fake.playable(id);
        let _ = q.seek(id, SECS(100), None).await;
        pass(&q, 60).await;
        assert_eq!(q.position(), Some((id, SECS(25))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_song_starts_at_its_place_first_or_after_its_turn() {
        let (q, fake) = queue();
        let a = push_at(&q, "a", 60);
        let b = push_at(&q, "b", 80);
        q.settled().await;
        assert_eq!(starts(&fake), [(a, Some(SECS(60)))]);
        assert!(fake.calls().contains(&FakeCall::Prepare { id: b }));
        assert_eq!(q.position(), Some((a, SECS(60))));
        fake.playable(a);
        pass(&q, 5).await;
        assert_eq!(at(&q), 65);
        assert_eq!(
            q.current().expect("a").start_at,
            None,
            "it has started there"
        );
        fake.finish(a, SECS(5));
        q.settled().await;
        assert_eq!(starts(&fake).last(), Some(&(b, Some(SECS(80)))));
        assert_eq!(q.position(), Some((b, SECS(80))));
    }

    #[tokio::test]
    async fn a_filled_place_keeps_where_it_was() {
        let (q, fake) = queue();
        let held = |q: &Arc<GuildQueue>| {
            let r = q.reserve(user(1), "x".into(), Place::Back);
            let mut st = q.st();
            let item = st.entries.iter_mut().find(|i| i.entry.id == r.id());
            item.expect("held").entry.start_at = Some(SECS(70));
            drop(st);
            r
        };
        let first = held(&q);
        let filled = q.fill(first.id(), entry("x")).expect("filled");
        assert_eq!(filled.start_at, Some(SECS(70)));
        let second = held(&q);
        q.fill(second.id(), entry("y")).expect("filled");
        q.settled().await;
        fake.finish(first.id(), SECS(1));
        q.settled().await;
        assert_eq!(
            starts(&fake),
            [(first.id(), Some(SECS(70))), (second.id(), Some(SECS(70)))]
        );
        // What was found is shorter than the place: from the top.
        let third = held(&q);
        let mut short = entry("z");
        short.entry.meta.as_mut().expect("meta").duration = Some(SECS(70));
        let filled = q.fill(third.id(), short).expect("filled");
        assert_eq!(filled.start_at, None);
    }

    /// A song told to start at 60 s, with a listener and a watcher.
    async fn placed() -> (
        Arc<GuildQueue>,
        Arc<FakePlayer>,
        Arc<Heard>,
        Arc<Signals>,
        Uuid,
    ) {
        let (q, fake) = queue();
        let heard = Arc::new(Heard::default());
        q.add_listener(heard.clone());
        let a = push_at(&q, "a", 60);
        let signals = Signals::new(Watch::Keep);
        q.watch(
            a,
            &[SignalKind::Errored, SignalKind::Ended],
            signals.clone(),
        )
        .expect("queued");
        q.settled().await;
        (q, fake, heard, signals, a)
    }

    fn fail_seek(fake: &FakePlayer, id: Uuid) {
        let ending = Ending {
            play_time: Duration::ZERO,
            position: Duration::ZERO,
            kind: EndKind::Failed {
                reason: FailReason::Seek,
                error: "cannot seek".into(),
            },
        };
        fake.emit(PlayerEvent::Errored(id, ending.clone()));
        fake.emit(PlayerEvent::Ended(id, ending));
    }

    #[tokio::test]
    async fn a_start_that_fails_is_played_once_from_the_top() {
        // Before it was playable; and a seek that failed after it was.
        for (playable, seek) in [(false, false), (false, true), (true, true)] {
            let (q, fake, heard, signals, a) = placed().await;
            let b = push(&q, &["b"])[0];
            if playable {
                fake.playable(a);
            }
            if seek {
                fail_seek(&fake, a);
            } else {
                fake.fail(a, "403");
            }
            q.settled().await;
            assert_eq!(starts(&fake), [(a, Some(SECS(60))), (a, None)]);
            assert_eq!(ids(&q), [a, b]);
            assert_eq!(q.position(), Some((a, SECS(0))));
            assert!(heard.ended().is_empty(), "{:?}", heard.ended());
            assert!(signals.heard().is_empty(), "{:?}", signals.heard());
            // The second failure is the song's.
            fake.fail(a, "403 again");
            q.settled().await;
            assert_eq!(heard.ids(), [a]);
            assert_eq!(signals.heard().len(), 2);
            assert_eq!(q.current().map(|e| e.id), Some(b));
            assert_eq!(starts(&fake).len(), 3);
        }
    }

    #[tokio::test]
    async fn starting_over_keeps_the_pause_and_the_repeat() {
        let (q, fake, _heard, _signals, a) = placed().await;
        assert!(q.set_paused(true));
        assert!(q.set_looping(true));
        q.settled().await;
        fake.clear_calls();
        fake.fail(a, "403");
        q.settled().await;
        let calls = fake.calls();
        assert!(
            matches!(
                calls.as_slice(),
                [
                    FakeCall::Play { start_at: None, .. },
                    FakeCall::Pause,
                    FakeCall::Looping(true)
                ]
            ),
            "{calls:?}"
        );
        assert!(q.paused() && q.looping());
    }

    #[tokio::test]
    async fn a_song_that_breaks_off_after_it_started_is_not_played_again() {
        let (q, fake, heard, _signals, a) = placed().await;
        fake.playable(a);
        let ending = Ending {
            play_time: SECS(9),
            position: SECS(69),
            kind: EndKind::Failed {
                reason: FailReason::BrokeOff,
                error: "reset".into(),
            },
        };
        fake.emit(PlayerEvent::Ended(a, ending));
        q.settled().await;
        assert_eq!(heard.ids(), [a]);
        assert!(q.is_empty());
    }

    #[tokio::test]
    async fn a_seek_somebody_asked_for_fails_as_it_always_did() {
        let (q, fake, heard, _signals, a) = placed().await;
        fake.playable(a);
        q.settled().await;
        fake.set_seek_result(Err(TrackGone("no".into())));
        let _ = q.seek(a, SECS(90), None).await;
        fail_seek(&fake, a);
        q.settled().await;
        assert_eq!(heard.ids(), [a]);
        assert_eq!(starts(&fake).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_length_of_zero_is_no_length() {
        let (q, fake) = queue();
        let mut new = entry("live");
        new.entry.meta.as_mut().expect("meta").duration = Some(Duration::ZERO);
        let new = vec![new];
        let id = q.push_back(NewBlock::of(&new), new).1[0].id;
        fake.playable(id);
        pass(&q, 30).await;
        assert_eq!(at(&q), 30);
    }

    /// Only the current song is started again.
    #[tokio::test]
    async fn a_song_taken_away_before_it_started_is_not_played_again() {
        let (q, fake, _heard, _signals, a) = placed().await;
        let b = push_at(&q, "b", 80);
        q.skip_current(None).expect("skipped");
        q.settled().await;
        fake.fail(a, "403");
        q.settled().await;
        assert_eq!(starts(&fake), [(a, Some(SECS(60))), (b, Some(SECS(80)))]);
        assert_eq!(ids(&q), [b]);
    }

    /// A player whose seek confirms twenty seconds late.
    struct LateSeek(Arc<FakePlayer>);

    #[async_trait]
    impl Player for LateSeek {
        async fn play(&self, req: PlayRequest) {
            self.0.play(req).await;
        }
        async fn prepare(&self, _req: PlayRequest) {}
        async fn forget_prepared(&self) {}
        async fn stop(&self, _id: Uuid) {}
        async fn pause(&self) {}
        async fn resume(&self) {}
        async fn set_volume(&self, _volume: f32) {}
        async fn set_looping(&self, _on: bool) {}
        async fn seek(&self, _id: Uuid, _to: Duration) -> Result<(), TrackGone> {
            tokio::time::sleep(SECS(20)).await;
            Ok(())
        }
        async fn progress(&self, _id: Uuid) -> Option<Progress> {
            None
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_seek_that_confirms_late_still_moves_the_clock() {
        let made: Arc<Mutex<Option<Arc<FakePlayer>>>> = Arc::default();
        let keep = made.clone();
        let factory: PlayerFactory = Arc::new(move |_, events| {
            let fake = FakePlayer::new(events);
            *keep.lock().unwrap() = Some(fake.clone());
            Arc::new(LateSeek(fake))
        });
        let q = GuildQueue::new(G, Voices::offline().of(G), &factory);
        let fake = made.lock().unwrap().clone().expect("made");
        let id = push(&q, &["a"])[0];
        fake.playable(id);
        q.settled().await;
        assert_eq!(
            q.seek(id, SECS(90), Some(SECS(10))).await,
            SeekOutcome::TimedOut
        );
        tokio::time::sleep(SECS(15)).await;
        // It confirmed at 20 s, five seconds ago.
        assert_eq!(at(&q), 95);
    }

    /// A song picked up part-way is shown there while the player still says it
    /// is at the start; once it has got there, the player is believed again.
    #[tokio::test(start_paused = true)]
    async fn the_position_is_the_clocks_until_the_player_is_at_the_songs_place() {
        let (q, fake) = queue();
        let mut new = entry("a");
        new.entry.start_at = Some(SECS(117));
        let id = new.entry.id;
        q.push_back(NewBlock::of(std::slice::from_ref(&new)), vec![new]);
        let says = |secs: u64| {
            fake.set_progress(Some(Progress {
                position: SECS(secs),
                play_time: Duration::ZERO,
                volume: 1.0,
            }));
        };
        let shown = async || q.playback().await.map(|p| p.position);
        says(0);
        assert_eq!(shown().await, Some(SECS(117)), "not ready yet");
        fake.playable(id);
        q.settled().await;
        tokio::time::advance(SECS(2)).await;
        assert_eq!(shown().await, Some(SECS(119)));
        says(120);
        assert_eq!(shown().await, Some(SECS(120)), "it got there");
        says(1);
        assert_eq!(shown().await, Some(SECS(1)), "and is believed after");
    }
}
