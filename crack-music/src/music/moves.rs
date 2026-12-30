//! A person's queue going between a server's list and their shelf, composed of
//! the operations on each. No rule is decided here: whoever calls says where
//! and whether an image is left.
//!
//! The shelf is held throughout ([`SlotGuard`]) and its memory is the truth.
//! A move changes a server's list and keeps the shelf under one lease, with
//! nothing waited for in between, and writes the store once, when it has done
//! all it will and let go of every lease. A write that fails undoes nothing:
//! the shelf is written again later.
//!
//! So a move dropped at any wait leaves each song either in a list or on the
//! shelf. One exception: [`load`] and [`move_to`] hold the places still loading
//! while they write, and one dropped then gives those up.

use super::{
    audit::Actor,
    door,
    queue::{self, PutDown},
    shelf::{NothingActive, SlotBusy, SlotGuard, Whereabouts},
    turn::Turn,
    MusicData, PlaybackOwner,
};
use crack_common::{errors::CrackedError, messages::SAVED_QUEUE_LABEL};
use serenity::all::{GuildId, UserId};

/// What [`save`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    /// How many songs are on the shelf now.
    pub songs: usize,
    /// How many of the owner's own could not be brought and did not come.
    pub stayed: usize,
    /// Whether a copy of the songs was left in the server, as an image.
    pub copied: bool,
}

/// What [`move_to`] did.
#[derive(Debug, Default)]
pub struct MovedTo {
    /// What went into the server. 🔑 The caller looks up what `loading` holds:
    /// a place dropped unfilled is given up.
    pub put: PutDown,
    /// How many of the owner's own could not be brought and stayed behind.
    pub stayed: usize,
    /// Why the load was refused after the save: the queue has left its server
    /// and is parked.
    pub parked: Option<CrackedError>,
}

/// The server the slot is active in.
fn active_in(slot: &SlotGuard) -> Option<GuildId> {
    match slot.slot()?.at {
        Whereabouts::Active { guild, .. } => Some(guild),
        Whereabouts::Parked { .. } => None,
    }
}

/// What the block of the slot's songs is called in a server.
fn label(slot: &SlotGuard) -> String {
    let name = slot.slot().and_then(|queue| queue.name.clone());
    name.unwrap_or_else(|| SAVED_QUEUE_LABEL.to_owned())
}

/// Park the active queue with the owner's waiting songs in its server. With
/// `image`, they stay there too, as an image that is locked or not. With
/// nothing to take, the queue is used up; what stayed plays out there.
///
/// # Errors
///
/// Nothing changed: no active queue, or a game in the server.
pub async fn save(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    image: Option<bool>,
) -> Result<Moved, CrackedError> {
    let moved = park_from_server(data, slot, actor, image).await?;
    slot.commit().await;
    Ok(moved)
}

/// [`save`] up to the write: the shelf is kept and not yet stored.
pub(crate) async fn park_from_server(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    image: Option<bool>,
) -> Result<Moved, CrackedError> {
    park_from_server_as(data, slot, actor, image, PlaybackOwner::Free).await
}

/// [`park_from_server`] with the lease taken as `as_`.
pub(crate) async fn park_from_server_as(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    image: Option<bool>,
    as_: PlaybackOwner,
) -> Result<Moved, CrackedError> {
    let guild = active_in(slot).ok_or(NothingActive)?;
    let owner = slot.owner();
    let guard = data.lock_queue(guild, as_, actor).await?;
    // The last wait before the list changes; none until the shelf is kept.
    let room = guard.room().await;
    // The bot may have left while the lease was waited for: the songs are then
    // in the list it left, and this lease is on an empty one.
    if let Some(songs) = door::take_left(data, slot) {
        return Ok(Moved {
            songs,
            stayed: 0,
            copied: false,
        });
    }
    let taken = match image {
        None => queue::lift_in(&guard, room, owner),
        Some(locked) => queue::copy_in(&guard, room, owner, locked),
    };
    let songs = taken.songs.len();
    slot.park(taken.songs)?;
    slot.keep();
    Ok(Moved {
        songs,
        stayed: taken.stayed,
        copied: image.is_some() && songs > 0,
    })
}

/// Put the parked queue of the slot into `guild`, where it is then active, and
/// end the owner's image there. 🔑 The caller looks up what `loading` holds: a
/// place dropped unfilled is given up.
///
/// # Errors
///
/// Nothing changed: the slot is active or has no songs, or there is a game in
/// `guild`.
pub async fn load(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    guild: GuildId,
) -> Result<PutDown, CrackedError> {
    let put = put_in_server(data, slot, actor, guild, false).await?;
    slot.commit().await;
    Ok(put)
}

/// [`load`] up to the write: the shelf is kept and not yet stored. With
/// `connected`, the bot must still be in voice there once the lease is held.
async fn put_in_server(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    guild: GuildId,
    connected: bool,
) -> Result<PutDown, CrackedError> {
    if active_in(slot).is_some() {
        return Err(SlotBusy.into());
    }
    let owner = slot.owner();
    let label = label(slot);
    let guard = data.lock_queue(guild, PlaybackOwner::Free, actor).await?;
    // The last wait before the list changes; none until the shelf is kept.
    let room = guard.room().await;
    if connected && room.is_none() {
        return Err(CrackedError::NotConnected);
    }
    let songs = slot.take(guild)?;
    let put = queue::put_down_in(&guard, room, &Turn::own(owner), &label, &songs);
    slot.keep();
    queue::end_image_in(&guard, room, owner, true);
    // The bot left after the lease was taken, and nobody else will look for
    // what was just put down: back to the shelf.
    if guard.queue().dropped().is_some() {
        door::take_from(data, slot, std::slice::from_ref(guard.queue()));
    }
    Ok(put)
}

/// Bring the slot's queue to `guild`: saved from where it is active, then
/// loaded. Already active there, or used up by the save, it puts nothing down.
///
/// # Errors
///
/// Nothing changed, as [`save`] and [`load`]. A load refused after the save is
/// not an error: see [`MovedTo::parked`].
pub async fn move_to(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    guild: GuildId,
    image: Option<bool>,
) -> Result<MovedTo, CrackedError> {
    let (moved, changed) = move_unwritten(data, slot, actor, guild, image, false).await?;
    if changed {
        slot.commit().await;
    }
    Ok(moved)
}

/// [`move_to`] up to the write: the shelf is kept and not yet stored. `true`:
/// it changed. With `connected`, a bot that has left `guild` by the time its
/// lease is held takes nothing there.
pub(crate) async fn move_unwritten(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    guild: GuildId,
    image: Option<bool>,
    connected: bool,
) -> Result<(MovedTo, bool), CrackedError> {
    // Asked first, so that a game there changes nothing anywhere.
    if data.playback_owner(guild) != PlaybackOwner::Free {
        return Err(CrackedError::GameInProgress);
    }
    let mut moved = MovedTo::default();
    let saved = match active_in(slot) {
        Some(from) if from == guild => return Ok((moved, false)),
        Some(_) => {
            let moving = slot.slot().map(|queue| queue.id);
            moved.stayed = park_from_server(data, slot, actor.clone(), image)
                .await?
                .stayed;
            // Used up: the queue now in the slot is another one.
            if slot.slot().map(|queue| queue.id) != moving {
                return Ok((moved, true));
            }
            true
        },
        None => false,
    };
    match put_in_server(data, slot, actor, guild, connected).await {
        Ok(put) => moved.put = put,
        Err(refused) if saved => moved.parked = Some(refused),
        Err(refused) => return Err(refused),
    }
    Ok((moved, true))
}

/// End `owner`'s image in `guild`; returns how many songs that removed.
///
/// # Errors
///
/// There is a game in `guild`.
pub async fn reclaim(
    data: &MusicData,
    owner: UserId,
    actor: Actor,
    guild: GuildId,
) -> Result<usize, CrackedError> {
    let guard = data.lock_queue(guild, PlaybackOwner::Free, actor).await?;
    Ok(queue::end_image(&guard, owner).await)
}

#[cfg(test)]
mod tests;
