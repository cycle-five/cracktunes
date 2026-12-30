//! The clock over people's queues: it saves a queue when its owner has been out
//! of the bot's voice channel long enough, retires one that is used up, and
//! writes shelves. Nothing is posted, and nothing is read from the store.

use crate::music::{
    audit::{Actor, BotReason},
    door, moves,
    policy::{self, Playing},
    shelf::{Shelf, Whereabouts},
    MusicData, PlaybackOwner,
};
use crack_common::errors::CrackedError;
use serenity::all::{Cache, Guild, GuildId, UserId};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{task::JoinHandle, time::Instant};
use uuid::Uuid;

/// How often [`Keeper::run`] looks.
const EVERY: Duration = Duration::from_secs(10);

/// How often, at most, the songs last known of one person are written.
const WRITE_EVERY: Duration = Duration::from_secs(30);

/// How long saving one queue may wait for its server. The queues are looked at
/// one after another.
const PARK_LIMIT: Duration = Duration::from_secs(5);

/// The longest the shelves the store would not take are left before another
/// try.
const RETRY_AT_MOST: Duration = Duration::from_secs(120);

/// Who is there to hear the bot.
pub trait Listeners: Send + Sync {
    /// Who is in the bot's channel; `None`: the bot is in none, or unknown.
    fn of(&self, guild: GuildId) -> Option<HashSet<UserId>>;
}

/// [`Listeners`] as serenity's cache has the voice states.
pub struct CacheListeners(Arc<Cache>);

impl CacheListeners {
    #[must_use]
    pub fn new(cache: Arc<Cache>) -> Self {
        Self(cache)
    }
}

impl Listeners for CacheListeners {
    fn of(&self, guild: GuildId) -> Option<HashSet<UserId>> {
        let me = self.0.current_user().id;
        let guild = guild.to_guild_cached(&self.0)?;
        listening(&guild, me)
    }
}

/// Everyone in the channel `me` is in; `None` when it is in none.
fn listening(guild: &Guild, me: UserId) -> Option<HashSet<UserId>> {
    let channel = guild.voice_states.get(&me)?.channel_id?;
    Some(
        guild
            .voice_states
            .iter()
            .filter(|state| state.channel_id == Some(channel))
            .map(|state| state.user_id)
            .collect(),
    )
}

/// What is known of an owner and the channel.
#[derive(Debug, Clone, Copy)]
enum Presence {
    /// Not in it since the queue has been where it is: nothing to leave.
    NeverSeen,
    Here,
    AwaySince(Instant),
}

impl Presence {
    /// What is known after a look that found them `here` or not. `came_back`:
    /// a restart put the queue back, so they were there before it.
    fn next(self, here: bool, came_back: bool, now: Instant) -> Self {
        match self {
            _ if here => Self::Here,
            Self::NeverSeen if !came_back => Self::NeverSeen,
            Self::NeverSeen | Self::Here => Self::AwaySince(now),
            Self::AwaySince(since) => Self::AwaySince(since),
        }
    }

    fn away_for(self, now: Instant) -> Option<Duration> {
        match self {
            Self::AwaySince(since) => Some(now.duration_since(since)),
            Self::NeverSeen | Self::Here => None,
        }
    }
}

/// The server and id of the queue the slot holds, when it is active.
fn active_slot(shelf: &Shelf) -> Option<(GuildId, Uuid)> {
    let slot = shelf.slot()?;
    match slot.at {
        Whereabouts::Active { guild, .. } => Some((guild, slot.id)),
        Whereabouts::Parked { .. } => None,
    }
}

/// Looks at every active queue, one [`tick`](Self::tick) at a time.
pub struct Keeper {
    data: MusicData,
    listeners: Arc<dyn Listeners>,
    /// By owner, server and queue: what was seen in one server says nothing
    /// of another.
    away: HashMap<(UserId, GuildId, Uuid), Presence>,
    /// Whose songs were written less than [`WRITE_EVERY`] ago, and when.
    written: HashMap<UserId, Instant>,
    /// The last retry of the shelves whose write failed; how many stayed so.
    flushing: Option<JoinHandle<usize>>,
    /// When it began.
    flushed_at: Option<Instant>,
    /// How many retries in a row left some unsaved.
    failed: u32,
}

impl Keeper {
    #[must_use]
    pub fn new(data: MusicData, listeners: Arc<dyn Listeners>) -> Self {
        Self {
            data,
            listeners,
            away: HashMap::new(),
            written: HashMap::new(),
            flushing: None,
            flushed_at: None,
            failed: 0,
        }
    }

    /// Look at every active queue once, as things are at `now`. A shelf that is
    /// held is left for the next time.
    pub async fn tick(&mut self, now: Instant) {
        if self.data.slots.clock_stopped() {
            return;
        }
        self.written
            .retain(|_, at| now.duration_since(*at) < WRITE_EVERY);
        let active = self.data.slots.active();
        self.forget(&active);
        // Each server is asked once.
        let mut rooms = HashMap::new();
        for (user, guild, id) in active {
            // The shutdown may begin while this tick is under way.
            if self.data.slots.clock_stopped() {
                break;
            }
            if let Err(error) = self.look_at(user, guild, id, now, &mut rooms).await {
                tracing::warn!(%user, %guild, %error, "a queue was not saved");
            }
        }
        self.see_to_finishing();
        self.retry_writes(now).await;
    }

    /// Retire the queues whose finishing song has ended, and save those whose
    /// room has gone.
    fn see_to_finishing(&self) {
        for (user, guild) in self.data.slots.finishing() {
            if self.data.slots.clock_stopped() {
                break;
            }
            // A game has the list: nothing in it says anything about the queue.
            if self.data.playback_owner(guild) != PlaybackOwner::Free {
                continue;
            }
            let Some(mut slot) = self.data.slots.try_open(user) else {
                continue;
            };
            if door::settle(&self.data, &mut slot) {
                slot.keep();
                drop(slot);
                self.data.slots.write_later(user);
            }
        }
    }

    /// [`Self::tick`] every [`EVERY`], for ever.
    pub async fn run(mut self) {
        let mut every = tokio::time::interval(EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            self.tick(Instant::now()).await;
        }
    }

    /// Forget what was seen of queues that are no longer where they were. One
    /// whose shelf is held is kept: it cannot be told.
    fn forget(&mut self, active: &[(UserId, GuildId, Uuid)]) {
        let active: HashSet<_> = active.iter().copied().collect();
        let slots = &self.data.slots;
        self.away.retain(|key, _| {
            let &(user, guild, id) = key;
            active.contains(key)
                || slots
                    .peek(user)
                    .is_none_or(|shelf| active_slot(&shelf) == Some((guild, id)))
        });
    }

    async fn look_at(
        &mut self,
        user: UserId,
        guild: GuildId,
        id: Uuid,
        now: Instant,
        rooms: &mut HashMap<GuildId, Option<HashSet<UserId>>>,
    ) -> Result<(), CrackedError> {
        // A game has the list: nothing in it says anything about the queue.
        if self.data.playback_owner(guild) != PlaybackOwner::Free {
            return Ok(());
        }
        let Some(mut slot) = self.data.slots.try_open(user) else {
            return Ok(());
        };
        // Moved since it was listed.
        if active_slot(&slot) != Some((guild, id)) {
            return Ok(());
        }
        let changed = door::settle(&self.data, &mut slot);
        if active_slot(&slot).is_none() {
            // Used up.
            slot.keep();
            drop(slot);
            self.away.remove(&(user, guild, id));
            self.data.slots.write_later(user);
            return Ok(());
        }
        let listeners = &self.listeners;
        if let Some(here) = rooms.entry(guild).or_insert_with(|| listeners.of(guild)) {
            let presence = self
                .away
                .entry((user, guild, id))
                .or_insert(Presence::NeverSeen);
            let came_back = slot.came_back() == Some(id);
            *presence = presence.next(here.contains(&user), came_back, now);
            if policy::has_left(&self.data.rules, presence.away_for(now)) {
                let actor = Actor::bot(BotReason::Left);
                let image = policy::image(&self.data.rules);
                let playing = Playing::Finishes;
                let park = moves::park_from_server(&self.data, &mut slot, actor, image, playing);
                // Dropped at either of its waits, it has changed nothing.
                let Ok(parked) = tokio::time::timeout(PARK_LIMIT, park).await else {
                    tracing::warn!(%user, %guild, "a server is stuck; a queue there is not saved");
                    return Ok(());
                };
                parked?;
                drop(slot);
                self.away.remove(&(user, guild, id));
                self.data.slots.write_later(user);
                return Ok(());
            }
        }
        // Not due: the shelf stays as it was, and the next look sees the same.
        if changed && !self.written.contains_key(&user) {
            slot.keep();
            drop(slot);
            self.written.insert(user, now);
            self.data.slots.write_later(user);
        }
        Ok(())
    }

    /// Write again what the store would not take, without waiting for it, and
    /// never two at once. While it keeps failing, twice as long is left before
    /// each next try.
    async fn retry_writes(&mut self, now: Instant) {
        if let Some(last) = self.flushing.take() {
            if !last.is_finished() {
                self.flushing = Some(last);
                return;
            }
            // Finished, so this does not wait.
            let left = last.await.unwrap_or_default();
            self.failed = if left == 0 { 0 } else { self.failed + 1 };
        }
        let doublings = self.failed.saturating_sub(1).min(8);
        let pause = (EVERY * 2_u32.pow(doublings)).min(RETRY_AT_MOST);
        let too_soon = |at| self.failed > 0 && now.duration_since(at) < pause;
        if self.flushed_at.is_some_and(too_soon) {
            return;
        }
        self.flushed_at = Some(now);
        let slots = self.data.slots.clone();
        self.flushing = Some(tokio::spawn(async move { slots.flush().await }));
    }
}

/// Run `keeper` in a task of its own, for the life of the runtime. A second
/// task logs if it dies.
pub fn spawn(keeper: Keeper) {
    let task = tokio::spawn(keeper.run());
    tokio::spawn(async move {
        if let Err(error) = task.await {
            tracing::error!(%error, "the queue keeper died; nobody's queue is saved on leaving");
        }
    });
}

#[cfg(test)]
mod tests;
