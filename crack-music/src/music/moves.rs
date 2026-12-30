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
    policy::Playing,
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

/// Park the active queue with the owner's songs in its server, the playing one
/// first. With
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
    let moved = park_from_server(data, slot, actor, image, Playing::Comes).await?;
    slot.commit().await;
    Ok(moved)
}

/// [`save`] up to the write: the shelf is kept and not yet stored.
pub(crate) async fn park_from_server(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    image: Option<bool>,
    playing: Playing,
) -> Result<Moved, CrackedError> {
    park_from_server_as(data, slot, actor, image, playing, PlaybackOwner::Free).await
}

/// [`park_from_server`] with the lease taken as `as_`.
pub(crate) async fn park_from_server_as(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    image: Option<bool>,
    playing: Playing,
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
        None => queue::lift_in(&guard, room, owner, playing),
        Some(locked) => queue::copy_in(&guard, room, owner, locked, playing),
    };
    let songs = taken.songs.len();
    match taken.finishing {
        Some(entry) => slot.park_finishing(taken.songs, (guild, entry))?,
        None => slot.park(taken.songs)?,
    }
    slot.keep();
    Ok(Moved {
        songs,
        stayed: taken.stayed,
        copied: image.is_some() && songs > 0,
    })
}

/// Take the song the slot's parked queue is finishing out of its server, to
/// the front of the queue, with the lease taken as `as_`; an image of it plays
/// on. Ended meanwhile, it was played. `true`: it is on the shelf.
pub(crate) async fn fetch_finishing(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    as_: PlaybackOwner,
) -> Result<bool, CrackedError> {
    let Some((guild, id)) = slot.finishing() else {
        return Ok(false);
    };
    let guard = data.lock_queue(guild, as_, actor).await?;
    // The last wait before the list changes; none until the shelf is kept.
    let room = guard.room().await;
    if door::settle(data, slot) {
        slot.keep();
    }
    if slot.finishing() != Some((guild, id)) {
        return Ok(false);
    }
    let song = queue::fetch_in(&guard, room, slot.owner(), id);
    let came = song.is_some();
    slot.fetched(song);
    slot.keep();
    Ok(came)
}

/// Put the parked queue of the slot into `guild`, where it is then active, and
/// end the owner's image there. A song the queue is finishing elsewhere is
/// fetched first; finishing in `guild`, or playing there as the image of the
/// queue's first song, it stays what plays and is the owner's again. 🔑 The
/// caller looks up what `loading` holds: a place dropped unfilled is given up.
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
    // Asked first, so that a game there fetches nothing from anywhere.
    if data.playback_owner(guild) != PlaybackOwner::Free {
        return Err(CrackedError::GameInProgress);
    }
    let owner = slot.owner();
    let label = label(slot);
    let loading = slot.slot().map(|queue| queue.id);
    // A queue that had only the song it was finishing is used up once that is
    // over: the one then in the slot is not the one asked for.
    let used_up = |slot: &SlotGuard| slot.slot().map(|queue| queue.id) != loading;
    if slot.finishing().is_some_and(|(there, _)| there != guild) {
        // One lease at a time: this one ends before the target's is asked for.
        fetch_finishing(data, slot, actor.clone(), PlaybackOwner::Free).await?;
        if used_up(slot) {
            return Ok(PutDown::default());
        }
    }
    let guard = data.lock_queue(guild, PlaybackOwner::Free, actor).await?;
    // The last wait before the list changes; none until the shelf is kept.
    let room = guard.room().await;
    if connected && room.is_none() {
        return Err(CrackedError::NotConnected);
    }
    // The song finishing here may have ended.
    if door::settle(data, slot) {
        slot.keep();
        if used_up(slot) {
            return Ok(PutDown::default());
        }
    }
    let finishing = slot.finishing().map(|(_, entry)| entry);
    let mut songs = slot.take(guild)?;
    let next = songs.first();
    let resumed = queue::reclaim_playing_in(&guard, room, owner, finishing, next);
    if resumed && finishing.is_none() {
        songs.remove(0);
    }
    let mut put = queue::put_down_in(&guard, room, &Turn::own(owner), &label, &songs);
    if resumed {
        put.kept = 1;
        if let Some(songs) = guard.queue().own_songs(owner) {
            slot.seen(songs);
        }
    }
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
            let parked = park_from_server(data, slot, actor.clone(), image, Playing::Comes).await?;
            moved.stayed = parked.stayed;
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
