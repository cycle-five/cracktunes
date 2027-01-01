//! The one door for a person's songs. It holds their shelf, then the server's
//! lease: it brings their queue where they ask, as the policy says, and lets
//! songs be added there.
//!
//! The shelf is held from the decision until the places are reserved and the
//! shelf is kept, so that nothing moves the queue in between. Nothing is looked
//! up meanwhile: a turn, a shelf and a lease all end with the call.
//!
//! Songs go back to their shelves here too, when a server's list is emptied
//! ([`empty`]) or the bot has left.
//!
//! What adds songs gets its turn here and cannot keep it:
//!
//! ```no_run
//! # use crack_music::music::{audit::Actor, door, MusicData};
//! # use serenity::all::{GuildId, UserId};
//! # async fn play(data: &MusicData, user: UserId, guild: GuildId, actor: Actor) {
//! let mut owner = None;
//! let _ = door::adding(data, user, guild, actor, async |_guard, turn| {
//!     owner = Some(turn.owner());
//!     Ok(())
//! })
//! .await;
//! # }
//! ```
//!
//! ```compile_fail
//! # use crack_music::music::{audit::Actor, door, MusicData};
//! # use serenity::all::{GuildId, UserId};
//! # async fn play(data: &MusicData, user: UserId, guild: GuildId, actor: Actor) {
//! let mut kept = None;
//! let _ = door::adding(data, user, guild, actor, async |_guard, turn| {
//!     kept = Some(turn);
//!     Ok(())
//! })
//! .await;
//! drop(kept);
//! # }
//! ```

use crate::music::{
    audit::{self, track_ref_of, Action, Actor, AuditEvent, BotReason},
    guild_queue::{Emptying, GuildQueue, Reservation},
    lookup::{source_of, Lookup},
    moves,
    ops::{self, Filled},
    policy::{self, on_add, on_bring, Emptied, Fate, OnAdd, OnBring, Playing, SlotAt},
    resolver::{Job, Kind, RunError},
    shelf::{InSlot, PersonQueue, SlotGuard, Whereabouts},
    turn::Turn,
    view::{QueueEntry, Requester, Standing},
    MusicData, PlaybackOwner, QueueGuard,
};
use crack_common::{errors::CrackedError, messages::MOVE_FAILED};
use crack_types::QueryType;
use futures::{future::join_all, stream::FuturesUnordered, StreamExt};
use serenity::all::{ChannelId, GuildId, UserId};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

/// How many places behind the front of the queue a song counts as playing
/// soon: it is looked up ahead of everything that plays later.
pub const SOON: usize = 3;

/// How often [`look_up`] checks that it still has places to fill while it
/// waits for the next result.
const TICK: Duration = Duration::from_secs(1);

/// What [`adding`] did.
#[derive(Debug, Default)]
pub struct Entered<T> {
    /// What the add answered.
    pub value: T,
    /// How many songs came from another server, apart from any added now.
    pub brought: usize,
    /// How many of the owner's own could not be brought and stayed there.
    pub stayed: usize,
}

/// What [`bring`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Brought {
    /// The queue's songs are here now, and `stayed` of them that could not be
    /// brought are where they were. `count` is 0 when all of them stayed.
    Songs { count: usize, stayed: usize },
    /// The queue was active here before.
    AlreadyHere,
    /// There was nothing to bring.
    Nothing,
    /// The queue in front has no songs, and one saved behind it has.
    EmptyInFront,
}

/// Where the slot is, seen from `guild`.
fn slot_at(slot: &SlotGuard, guild: GuildId) -> SlotAt {
    match slot.slot().map(|queue| &queue.at) {
        None => SlotAt::Empty,
        Some(Whereabouts::Parked { .. }) => SlotAt::Parked,
        Some(Whereabouts::Active { guild: there, .. }) if *there == guild => SlotAt::Here,
        Some(Whereabouts::Active { .. }) => SlotAt::Elsewhere,
    }
}

/// The server and id of the slot's queue, when it is active.
fn active(slot: &SlotGuard) -> Option<(GuildId, Uuid)> {
    let queue = slot.slot()?;
    match queue.at {
        Whereabouts::Active { guild, .. } => Some((guild, queue.id)),
        Whereabouts::Parked { .. } => None,
    }
}

/// The server `user`'s queue is active in, when it is not `here`. It loads
/// nothing and waits for nobody.
#[must_use]
pub fn active_elsewhere(data: &MusicData, user: UserId, here: GuildId) -> Option<GuildId> {
    match data.slots.in_slot(user) {
        InSlot::Read(Some((guild, _))) if guild != here => Some(guild),
        InSlot::Read(_) | InSlot::Unread => None,
    }
}

/// Who emptied a list by doing something: the person, else it emptied itself.
#[must_use]
pub fn emptied_by(actor: &Actor) -> Emptied {
    actor.user().map_or(Emptied::ByItself, Emptied::ByMember)
}

/// Save the slot's queue from the dropped `lists` of its server that have its
/// songs: parked, or destroyed when its owner made the bot leave. Kept and
/// written at once, as the songs are out of the lists. `None`: none has any,
/// and nothing changed; else how many songs were parked.
pub(crate) fn take_from(
    data: &MusicData,
    slot: &mut SlotGuard,
    lists: &[Arc<GuildQueue>],
) -> Option<usize> {
    let (guild, id) = active(slot)?;
    let owner = slot.owner();
    let mut songs = Vec::new();
    let (mut found, mut destroy) = (false, false);
    for list in lists {
        let Some(dropped) = list.dropped() else {
            continue;
        };
        let park = policy::on_emptied(emptied_by(&dropped.by), owner) == Fate::Park;
        let Some((lifted, gone)) = list.take_left(owner, park) else {
            continue;
        };
        found = true;
        if !park {
            destroy = true;
            continue;
        }
        if gone.is_empty() {
            continue;
        }
        list.mark_saved(owner);
        audit::emit(
            data.audit_tx.as_ref(),
            AuditEvent {
                at: chrono::Utc::now(),
                guild_id: guild,
                voice_channel: dropped.room,
                actor: dropped.by,
                action: Action::Lift {
                    owner,
                    tracks: gone.iter().map(track_ref_of).collect(),
                },
            },
        );
        songs.extend(lifted.songs);
    }
    if !found {
        return None;
    }
    let count = songs.len();
    if destroy {
        slot.destroy(id);
    } else {
        // The slot is active, so there is one to park.
        let _ = slot.park(songs);
    }
    slot.keep();
    data.slots.write_later(owner);
    Some(count)
}

/// [`take_from`] every dropped list of the server the slot is active in.
pub(crate) fn take_left(data: &MusicData, slot: &mut SlotGuard) -> Option<usize> {
    let (guild, _) = active(slot)?;
    take_from(data, slot, &data.queues.leaving(guild))
}

/// The dropped `list` still has the song the slot's queue was finishing there:
/// save it, first in the queue, unless whoever made the bot leave was its
/// owner, who is done with it.
fn take_finishing(data: &MusicData, slot: &mut SlotGuard, list: &Arc<GuildQueue>, id: Uuid) {
    let owner = slot.owner();
    let Some(dropped) = list.dropped() else {
        return;
    };
    let park = policy::on_emptied(emptied_by(&dropped.by), owner) == Fate::Park;
    let fetched = list.fetch_playing(owner, id).filter(|_| park);
    let song = fetched.map(|(song, gone)| {
        list.mark_saved(owner);
        if let Some(entry) = gone {
            audit::emit(
                data.audit_tx.as_ref(),
                AuditEvent {
                    at: chrono::Utc::now(),
                    guild_id: list.guild(),
                    voice_channel: dropped.room,
                    actor: dropped.by,
                    action: Action::Lift {
                        owner,
                        tracks: vec![track_ref_of(&entry)],
                    },
                },
            );
        }
        song
    });
    slot.fetched(song);
    slot.keep();
    data.slots.write_later(owner);
}

/// See to the song the slot's parked queue is finishing: saved if the bot has
/// left its room, forgotten once it has ended. `true`: the shelf changed.
fn settle_finishing(data: &MusicData, slot: &mut SlotGuard) -> bool {
    let Some((guild, id)) = slot.finishing() else {
        return false;
    };
    // The live list is read first: one dropped after that is found among the
    // left ones.
    let playing = data
        .queues
        .existing(guild)
        .is_some_and(|queue| queue.is_playing(id));
    let mut left = data.queues.leaving(guild).into_iter();
    if let Some(list) = left.find(|list| list.is_playing(id)) {
        take_finishing(data, slot, &list, id);
        return true;
    }
    if !playing {
        slot.forget_finishing();
    }
    !playing
}

/// Make the slot agree with the server's list: refresh the last known songs,
/// or retire the queue when none of its songs waits or plays there. When the
/// bot has left, the queue is saved from the list it left, which is kept for
/// that ([`take_left`]). A parked queue is seen to for the song it is
/// finishing. `true`: the shelf changed. The change is the caller's to keep. It
/// waits for nothing.
pub(crate) fn settle(data: &MusicData, slot: &mut SlotGuard) -> bool {
    let Some((guild, _)) = active(slot) else {
        return settle_finishing(data, slot);
    };
    let owner = slot.owner();
    // The live list is read first: one dropped after that is found among the
    // left ones.
    let songs = data
        .queues
        .existing(guild)
        .and_then(|queue| queue.own_songs(owner));
    if take_left(data, slot).is_some() {
        return true;
    }
    match songs {
        Some(songs) => slot.seen(songs),
        // The slot is active, so there is one to retire.
        None => slot.used_up().is_ok(),
    }
}

/// Note on the slot's active queue exactly where its songs are now, however
/// little the playing one has moved since last noted. `true`: the shelf
/// changed.
pub(crate) fn note_places(data: &MusicData, slot: &mut SlotGuard) -> bool {
    let Some((guild, _)) = active(slot) else {
        return false;
    };
    let songs = data
        .queues
        .existing(guild)
        .and_then(|queue| queue.own_songs(slot.owner()));
    songs.is_some_and(|songs| slot.seen_exactly(songs))
}

/// Refuse what can take no songs, before anything is changed.
async fn ready(data: &MusicData, guild: GuildId) -> Result<(), CrackedError> {
    if data.playback_owner(guild) != PlaybackOwner::Free {
        return Err(CrackedError::GameInProgress);
    }
    if data.voices.of(guild).channel().await.is_none() {
        return Err(CrackedError::NotConnected);
    }
    Ok(())
}

/// What a move brought.
struct Travelled {
    count: usize,
    stayed: usize,
}

/// Bring the slot's queue to `guild` in a task of its own, so that a command
/// dropped meanwhile cannot cut it, and look up what still needs it.
async fn travel(
    data: &MusicData,
    mut slot: SlotGuard,
    actor: Actor,
    guild: GuildId,
) -> Result<(SlotGuard, Travelled), CrackedError> {
    let data = data.clone();
    let task = tokio::spawn(async move {
        let image = policy::image(&data.rules);
        let moved = moves::move_unwritten(&data, &mut slot, actor, guild, image, true).await;
        // Written whoever is still waiting.
        data.slots.write_later(slot.owner());
        let (moved, _) = moved?;
        let count = moved.put.ready + moved.put.loading.len() + moved.put.kept;
        look_up(&data, moved.put.loading);
        match moved.parked {
            Some(refused) => Err(refused),
            None => Ok((
                slot,
                Travelled {
                    count,
                    stayed: moved.stayed,
                },
            )),
        }
    });
    task.await.map_err(|error| {
        tracing::error!(%error, "a move did not finish");
        CrackedError::Other(MOVE_FAILED)
    })?
}

/// Run `add` under the server's lease, past the slot.
async fn beside_the_slot<T>(
    data: &MusicData,
    user: UserId,
    guild: GuildId,
    actor: Actor,
    add: impl AsyncFnOnce(&QueueGuard, &Turn) -> Result<T, CrackedError>,
) -> Result<Entered<T>, CrackedError> {
    let guard = data.lock_queue(guild, PlaybackOwner::Free, actor).await?;
    let value = add(&guard, &Turn::own(user)).await?;
    // Without a shelf, what went into a list the bot has left is lost.
    if data.slots.available() && guard.queue().dropped().is_some() {
        return Err(CrackedError::NotConnected);
    }
    Ok(Entered {
        value,
        brought: 0,
        stayed: 0,
    })
}

/// Hold `user`'s shelf, make the slot active in `guild` as the policy says,
/// then run `add` under the server's lease. `add` reserves places and adds what
/// is ready; it looks nothing up.
///
/// Without a database, or when the shelf cannot be read, `add` runs under the
/// lease and there is no more to it.
///
/// A queue started here drops none from a full shelf: [`make_room`] does, once
/// a song is really queued.
///
/// # Errors
///
/// There is a game in `guild` or the bot is not connected there, and nothing
/// changed; a move was refused; or `add` failed, and the shelf is as it was
/// with the queue where the move left it.
pub async fn adding<T>(
    data: &MusicData,
    user: UserId,
    guild: GuildId,
    actor: Actor,
    add: impl AsyncFnOnce(&QueueGuard, &Turn) -> Result<T, CrackedError>,
) -> Result<Entered<T>, CrackedError> {
    if !data.slots.available() {
        return beside_the_slot(data, user, guild, actor, add).await;
    }
    let slot = match data.slots.open(user).await {
        Ok(slot) => slot,
        Err(error) => {
            tracing::warn!(%user, %error, "a shelf cannot be read; adding without it");
            return beside_the_slot(data, user, guild, actor, add).await;
        },
    };
    let added = through(data, slot, guild, actor, add).await;
    data.slots.write_later(user);
    added
}

/// [`adding`] with the shelf held, up to the write. The lease is let go before
/// the shelf.
async fn through<T>(
    data: &MusicData,
    mut slot: SlotGuard,
    guild: GuildId,
    actor: Actor,
    add: impl AsyncFnOnce(&QueueGuard, &Turn) -> Result<T, CrackedError>,
) -> Result<Entered<T>, CrackedError> {
    let user = slot.owner();
    settle(data, &mut slot);
    ready(data, guild).await?;
    let mut moved = Travelled {
        count: 0,
        stayed: 0,
    };
    if on_add(slot_at(&slot, guild)) == OnAdd::MoveThenAdd {
        (slot, moved) = travel(data, slot, actor.clone(), guild).await?;
    }
    let guard = data.lock_queue(guild, PlaybackOwner::Free, actor).await?;
    // The bot may have left while the lease was waited for.
    if guard.voice().channel().await.is_none() {
        return Err(CrackedError::NotConnected);
    }
    // It may also have left and come back: the queue then sits in the list
    // left behind, and is saved from it before anything goes into the new one.
    settle(data, &mut slot);
    // Not active here: there was no queue, or it was parked, or it was used up.
    let started = slot_at(&slot, guild) != SlotAt::Here;
    if started {
        slot.start(None, guild)?;
    }
    let value = add(&guard, &Turn::own(user)).await?;
    if guard.queue().dropped().is_some() {
        // The bot left after the lease was taken, and nobody else will look
        // for what was just added: it goes to the shelf from here.
        take_from(data, &mut slot, std::slice::from_ref(guard.queue()));
    } else if !started || guard.queue().own_songs(user).is_some() {
        // Nothing in a queue just started: the shelf stays as it was.
        settle(data, &mut slot);
        slot.keep();
    }
    Ok(Entered {
        value,
        brought: moved.count,
        stayed: moved.stayed,
    })
}

/// What [`empty`] did.
#[derive(Debug, Default)]
pub struct Saved {
    /// How many people's songs were saved, not counting whoever emptied the
    /// room.
    pub people: usize,
    /// What the list held when it began. `None`: nothing is saved without a
    /// database, and everything goes as it did.
    there: Option<HashSet<Uuid>>,
    /// Keeps the list's order for what is saved from it and, unless the
    /// playing song finishes, keeps it from starting another: until this is
    /// dropped, after what removes the rest or without it.
    emptying: Option<Emptying>,
}

impl Saved {
    /// Whether what removes the rest of the list leaves `entry`: a person's own
    /// song that arrived since.
    #[must_use]
    pub fn stays(&self, entry: &QueueEntry) -> bool {
        entry.standing == Standing::Own
            && entry.requester_id().is_some()
            && self.there.as_ref().is_some_and(|t| !t.contains(&entry.id))
    }

    /// Whether the list held anything when it began.
    #[must_use]
    pub fn had_songs(&self) -> bool {
        self.there.as_ref().is_some_and(|there| !there.is_empty())
    }
}

/// Before `guild`'s list is emptied, put everyone's songs away: one person at a
/// time, their shelf and then the lease, parked or destroyed as the policy
/// says, and `playing` says what becomes of the playing song of anyone but
/// whoever emptied it. No image is left. The songs stay in the list only for whoever
/// emptied it, whose queue is gone: removing them is the caller's.
///
/// 🔑 Unless `playing` is left to finish, nothing starts in the list from here
/// until [`Saved`] is dropped: taking the playing song would else start what is
/// behind it. So the caller keeps it over its own stop. The song is taken
/// with the rest, not left for that stop, so that it is never both on a shelf
/// and in the list, whatever comes in between.
///
/// The lease is taken as whoever owns playback: a game that is starting stops
/// what was there.
pub async fn empty(
    data: &MusicData,
    guild: GuildId,
    how: Emptied,
    playing: Playing,
    actor: Actor,
) -> Saved {
    let mut saved = Saved::default();
    if !data.slots.available() {
        return saved;
    }
    let queue = data.queues.existing(guild);
    let entries = queue.as_ref().map(|q| q.entries()).unwrap_or_default();
    saved.there = Some(entries.iter().map(|e| e.id).collect());
    let halts = playing != Playing::Finishes;
    saved.emptying = queue.as_ref().map(|queue| queue.emptying(halts));
    let mut owners = queue.as_ref().map(|q| q.own_owners()).unwrap_or_default();
    // Whoever's song plays comes last, so that taking it starts nothing of
    // another's that is about to be saved.
    if let Some(last) = queue.and_then(|q| q.playing_requester()) {
        owners.retain(|owner| *owner != last);
        owners.push(last);
    }
    for owner in owners {
        // A shelf that is not in memory has no active queue.
        let Some(mut slot) = data.slots.open_loaded(owner).await else {
            continue;
        };
        // Neither their queue's room nor where it is finishing a song.
        let here = active(&slot).is_some_and(|(there, _)| there == guild);
        if !here && slot.finishing().is_none_or(|(there, _)| there != guild) {
            continue;
        }
        if settle(data, &mut slot) {
            slot.keep();
        }
        if let Some((there, id)) = active(&slot).filter(|(there, _)| *there == guild) {
            match policy::on_emptied(how, owner) {
                Fate::Destroy => {
                    slot.destroy(id);
                    slot.keep();
                },
                Fate::Park => {
                    let as_ = data.playback_owner(there);
                    let actor = actor.clone();
                    let park =
                        moves::park_from_server_as(data, &mut slot, actor, None, playing, as_);
                    match park.await {
                        Ok(moved) if moved.songs > 0 => saved.people += 1,
                        Ok(_) => {},
                        Err(error) => {
                            tracing::warn!(%owner, %guild, %error, "a queue was not saved");
                        },
                    }
                },
            }
        } else if slot.finishing().is_some_and(|(there, _)| there == guild)
            && playing != Playing::Finishes
        {
            // The room a saved queue was finishing a song in is ending.
            match policy::on_emptied(how, owner) {
                Fate::Destroy => {
                    slot.forget_finishing();
                    slot.keep();
                },
                Fate::Park => {
                    let as_ = data.playback_owner(guild);
                    match moves::fetch_finishing(data, &mut slot, actor.clone(), as_).await {
                        Ok(came) => saved.people += usize::from(came),
                        Err(error) => {
                            tracing::warn!(%owner, %guild, %error, "a song was not saved");
                        },
                    }
                },
            }
        }
        drop(slot);
        data.slots.write_later(owner);
    }
    saved
}

/// Save what `owner` has in `list`, which the bot has left, and leave nothing
/// of theirs in it.
fn part(data: &MusicData, slot: &mut SlotGuard, list: &Arc<GuildQueue>) {
    let there = active(slot).map(|(guild, _)| guild);
    let there = there.or_else(|| slot.finishing().map(|(guild, _)| guild));
    let here = there == Some(list.guild());
    if here && settle(data, slot) {
        slot.keep();
        data.slots.write_later(slot.owner());
    }
    // What is left of theirs belongs to no active queue, and goes with the
    // room: a queue they start later must not be saved from it.
    let _ = list.take_left(slot.owner(), false);
}

/// The bot has left `room` in `guild`, as `actor` made it: drop the list, and
/// save everyone's songs from it, or destroy the queue of whoever that was.
/// Returns how many others' songs were saved.
///
/// It waits for nothing. A shelf that is held is seen to once it is let go, by
/// its holder or a task here, for [`policy::LEFT_FOR`] at most.
pub(crate) fn leave(
    data: &MusicData,
    guild: GuildId,
    actor: &Actor,
    room: Option<ChannelId>,
) -> usize {
    if !data.slots.available() {
        data.queues.remove(guild);
        return 0;
    }
    let Some((list, owners)) = data.queues.discard(guild, actor, room) else {
        return 0;
    };
    let mut held = Vec::new();
    for owner in owners {
        match data.slots.try_loaded(owner) {
            Ok(Some(mut slot)) => part(data, &mut slot, &list),
            // Not in memory: no queue of theirs is active.
            Ok(None) => {
                let _ = list.take_left(owner, false);
            },
            Err(_) => {
                // Saved once the shelf is let go, but the lookups end before
                // that: they are told now.
                let here = matches!(
                    data.slots.in_slot(owner),
                    InSlot::Read(Some((there, _))) if there == guild
                );
                if here && policy::on_emptied(emptied_by(actor), owner) == Fate::Park {
                    list.mark_moving(owner);
                }
                held.push(owner);
            },
        }
    }
    let saved = list.dropped().map(|d| d.saved).unwrap_or_default();
    // Those still held count if they have something to save.
    let waiting = held.iter().filter(|owner| {
        !saved.contains(owner)
            && list
                .own_songs(**owner)
                .is_some_and(|songs| !songs.is_empty())
    });
    let people = saved
        .iter()
        .chain(waiting)
        .filter(|&&owner| actor.user() != Some(owner))
        .count();
    if held.is_empty() {
        data.queues.forget(&list);
        return people;
    }
    let data = data.clone();
    tokio::spawn(async move {
        let (data_, list_) = (&data, &list);
        let all = join_all(held.into_iter().map(|owner| async move {
            if let Some(mut slot) = data_.slots.open_loaded(owner).await {
                part(data_, &mut slot, list_);
            }
        }));
        if tokio::time::timeout(policy::LEFT_FOR, all).await.is_err() {
            tracing::error!(%guild, "a shelf stayed held: songs of a list the bot left are lost");
        }
        data.queues.forget(&list);
    });
    people
}

/// Cut `user`'s shelf to its limit, once their active queue has a song that
/// is ready or playing. Returns what fell off, for its owner to be told. Call
/// it when something they asked for is really queued.
///
/// A shelf that is not in memory is left alone: its read failed when the song
/// was added, and is not waited for twice.
pub async fn make_room(data: &MusicData, user: UserId) -> Vec<PersonQueue> {
    let Some(mut slot) = data.slots.open_loaded(user).await else {
        return Vec::new();
    };
    let before = (*slot).clone();
    settle(data, &mut slot);
    let queued = match slot.slot().map(|queue| &queue.at) {
        Some(Whereabouts::Active { guild, .. }) => data
            .queues
            .existing(*guild)
            .is_some_and(|queue| queue.has_own_ready(user)),
        _ => false,
    };
    let fell_off = if queued { slot.trim() } else { Vec::new() };
    if *slot != before {
        slot.keep();
    }
    drop(slot);
    data.slots.write_later(user);
    fell_off
}

/// Why an empty `/play` in `guild` would have nothing to bring, so that the
/// bot need not join to say it: [`Brought::Nothing`] or
/// [`Brought::EmptyInFront`]. `None`: there is something, or a queue that is
/// here already. The shelf is made to agree with the lists first.
///
/// # Errors
///
/// The shelf cannot be read.
pub async fn nothing_to_bring(
    data: &MusicData,
    user: UserId,
    guild: GuildId,
) -> Result<Option<Brought>, CrackedError> {
    if !data.slots.available() {
        return Ok(Some(Brought::Nothing));
    }
    let mut slot = data.slots.open(user).await?;
    if settle(data, &mut slot) {
        slot.keep();
        data.slots.write_later(user);
    }
    Ok(nothing_in(data, &slot, guild))
}

/// [`nothing_to_bring`] of a shelf that is held and settled.
fn nothing_in(data: &MusicData, slot: &SlotGuard, guild: GuildId) -> Option<Brought> {
    let at = slot_at(slot, guild);
    if at == SlotAt::Empty {
        return Some(Brought::Nothing);
    }
    let front_empty =
        slot.slot().is_some_and(|queue| queue.len() == 0) && slot.finishing().is_none();
    let behind = slot.queues().skip(1).any(|queue| queue.len() > 0);
    match at {
        SlotAt::Parked if front_empty && behind => Some(Brought::EmptyInFront),
        SlotAt::Parked if front_empty => Some(Brought::Nothing),
        // Nothing of it there can be brought, and no upload waits to be told of.
        SlotAt::Elsewhere if front_empty && !behind => {
            let (there, _) = active(slot)?;
            let list = data.queues.existing(there)?;
            list.own_waiting(slot.owner())
                .is_empty()
                .then_some(Brought::Nothing)
        },
        _ => None,
    }
}

/// An empty `/play`: bring `user`'s queue to `guild`.
///
/// # Errors
///
/// The shelf cannot be read; there is a game in `guild` or the bot is not
/// connected there, and nothing changed; or the move was refused.
pub async fn bring(
    data: &MusicData,
    user: UserId,
    guild: GuildId,
    actor: Actor,
) -> Result<Brought, CrackedError> {
    if !data.slots.available() {
        return Ok(Brought::Nothing);
    }
    let slot = data.slots.open(user).await?;
    let brought = fetch(data, slot, guild, actor).await;
    data.slots.write_later(user);
    brought
}

/// [`bring`] with the shelf held, up to the write.
async fn fetch(
    data: &MusicData,
    mut slot: SlotGuard,
    guild: GuildId,
    actor: Actor,
) -> Result<Brought, CrackedError> {
    let before = (*slot).clone();
    settle(data, &mut slot);
    ready(data, guild).await?;
    let has_songs = |slot: &SlotGuard| {
        matches!(
            slot.slot().map(|queue| &queue.at),
            Some(Whereabouts::Parked { songs, finishing, .. })
                if !songs.is_empty() || finishing.is_some()
        )
    };
    let answer = match on_bring(slot_at(&slot, guild)) {
        OnBring::ResumeHere => Brought::AlreadyHere,
        OnBring::Nothing => Brought::Nothing,
        OnBring::LoadHere if !has_songs(&slot) => {
            nothing_in(data, &slot, guild).unwrap_or(Brought::Nothing)
        },
        OnBring::LoadHere | OnBring::MoveHere => {
            let (back, mut moved) = travel(data, slot, actor.clone(), guild).await?;
            slot = back;
            // The move used the queue up: the one now in the slot is what
            // there is to bring.
            if moved.count == 0 && has_songs(&slot) {
                let (back, next) = travel(data, slot, actor, guild).await?;
                slot = back;
                moved.count = next.count;
                moved.stayed += next.stayed;
            }
            match (moved.count, moved.stayed) {
                (0, 0) => Brought::Nothing,
                (count, stayed) => Brought::Songs { count, stayed },
            }
        },
    };
    if *slot != before {
        slot.keep();
    }
    Ok(answer)
}

/// Look up the places a move put down, in a task of its own, a few at a time in
/// the order they will play, and fill each as its result comes. A song that
/// cannot be found gives its place up, with a log line. A place removed
/// meanwhile is not looked up, and `/stop` and `/leave` end the lot.
pub fn look_up(data: &MusicData, loading: Vec<(Reservation, QueryType)>) {
    if loading.is_empty() {
        return;
    }
    tokio::spawn(fill_places(data.clone(), loading));
}

/// The body of [`look_up`]: the places are one queue's.
async fn fill_places(data: MusicData, loading: Vec<(Reservation, QueryType)>) {
    let Some((first, _)) = loading.first() else {
        return;
    };
    let queue = first.queue().clone();
    let guild = queue.guild();
    let ids: Vec<_> = loading.iter().map(|(place, _)| place.id()).collect();
    let owners: HashMap<_, _> = queue
        .entries()
        .iter()
        .filter_map(|entry| Some((entry.id, entry.requester_id()?)))
        .collect();
    // `/leave` discards the queue, and the orphan keeps its places pending.
    let live = |id| {
        data.queues
            .existing(guild)
            .is_some_and(|now| std::sync::Arc::ptr_eq(&now, &queue))
            && queue.is_pending(id)
    };
    let (resolver, owners) = (&data.resolver, &owners);
    let start = |place: Reservation, query: QueryType, kind: Kind| async move {
        let owner = owners.get(&place.id()).copied();
        let job = Job {
            guild,
            owner: owner.map_or(Requester::Auto, Requester::User),
            kind,
            block: Some(place.block()),
            place: Some(place.id()),
            label: crate::music::held::label_of(&query),
        };
        let source = source_of(&query);
        let lookup = Lookup {
            query,
            starts_now: place.starts_now(),
        };
        let found = resolver.run(job, lookup).await;
        (place, owner, source, found)
    };
    let window = resolver.limit().max(1);
    let mut waiting: HashMap<_, _> = loading
        .into_iter()
        .map(|(place, query)| (place.id(), (place, query)))
        .collect();
    // The places that play soon whose lookups are out.
    let mut near = HashSet::new();
    let mut results = FuturesUnordered::new();
    loop {
        // What plays soon, then the rest, each up to the resolver's worth at
        // a time, as a list is loaded.
        for (at, id) in queue.pending() {
            let soon = at <= SOON;
            let out = if soon { near.len() } else { results.len() };
            if out >= window {
                break;
            }
            if !live(id) {
                continue;
            }
            let asked = if let Some((place, query)) = waiting.remove(&id) {
                let kind = if soon { Kind::List } else { Kind::Fill };
                results.push(start(place, query, kind));
                true
            } else {
                // Asked for already, perhaps when it was further back.
                soon && ids.contains(&id) && !near.contains(&id) && resolver.hurry(id)
            };
            if soon && asked {
                near.insert(id);
            }
        }
        let next = match tokio::time::timeout(TICK, results.next()).await {
            Ok(next) => next,
            // A lookup that never returns must not outlive its places.
            Err(_) if ids.iter().any(|id| live(*id)) => continue,
            Err(_) => break,
        };
        let Some((place, owner, source, found)) = next else {
            break;
        };
        near.remove(&place.id());
        match found {
            // Stopped: give this place and every other up.
            Err(RunError::Cancelled) => break,
            Ok(found) if live(place.id()) => {
                let actor = Actor::bot(BotReason::Moved);
                match ops::fill(&data, actor, place, found.into_track(owner)).await {
                    Ok(Filled::Queued(_)) => crack_metrics::track_started(source, guild.get()),
                    Ok(_) => {},
                    Err(error) => tracing::warn!(%guild, %error, "a moved song was not queued"),
                }
            },
            Err(RunError::Lookup(error)) if live(place.id()) => {
                tracing::warn!(%guild, %error, "a moved song was not found");
                ops::fail(place).await;
            },
            // The place went meanwhile.
            Ok(_) | Err(RunError::Lookup(_)) => {},
        }
    }
}

#[cfg(test)]
mod tests;
