//! A person's queue going between a server's list and their shelf, composed of
//! the operations on each. No rule is decided here: whoever calls says where
//! and whether an image is left.
//!
//! The shelf is held throughout ([`SlotGuard`]). A server's lease is taken only
//! to change its list and let go before the shelf is committed. When a commit
//! fails, the server's list gets back what it had, except for places in the
//! play order. What cannot be given back, ending an image, waits for the
//! commit.
//!
//! A commit can reach the database and lose its answer. That reads as a
//! failure, so the songs are in the server again and also stored.

use super::{
    audit::Actor,
    queue::{self, PutDown},
    shelf::{NothingActive, SlotBusy, SlotGuard, Whereabouts},
    MusicData, PlaybackOwner,
};
use crack_common::{errors::CrackedError, messages::SAVED_QUEUE_LABEL};
use serenity::all::{GuildId, UserId};

/// What [`save`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    /// How many songs are on the shelf now.
    pub songs: usize,
    /// How many of the owner's own have no lasting link and did not come.
    pub stayed: usize,
}

/// What [`move_to`] did.
#[derive(Debug, Default)]
pub struct MovedTo {
    /// What went into the server. 🔑 The caller looks up what `loading` holds:
    /// a place dropped unfilled is given up.
    pub put: PutDown,
    /// How many of the owner's own have no lasting link and stayed behind.
    pub stayed: usize,
}

/// A [`save`] or [`move_to`] that failed.
#[derive(Debug)]
pub struct MoveFailed {
    pub error: CrackedError,
    /// What was lifted and has been put back. 🔑 The caller looks up what
    /// `loading` holds: a place dropped unfilled is given up.
    pub put_back: PutDown,
    /// How many of the owner's own have no lasting link, where the save got as
    /// far as looking.
    pub stayed: usize,
    /// The save worked and only the load failed: the queue has left the server
    /// it was active in, and is parked.
    pub parked: bool,
}

/// A failure before anything was lifted, or after it was safely parked.
impl From<CrackedError> for Box<MoveFailed> {
    fn from(error: CrackedError) -> Self {
        Box::new(MoveFailed {
            error,
            put_back: PutDown::default(),
            stayed: 0,
            parked: false,
        })
    }
}

/// The server the slot is active in.
fn active_in(slot: &SlotGuard) -> Option<GuildId> {
    match slot.slot()?.at {
        Whereabouts::Active(guild) => Some(guild),
        Whereabouts::Parked(_) => None,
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
/// A failed commit puts lifted songs back as one block at the back, which is
/// not where they were.
///
/// # Errors
///
/// Nothing changed, but for that place: no active queue, a game in the server,
/// or a shelf that could not be committed.
pub async fn save(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    image: Option<bool>,
) -> Result<Moved, Box<MoveFailed>> {
    let guild = active_in(slot).ok_or_else(|| CrackedError::from(NothingActive))?;
    let owner = slot.owner();
    let label = label(slot);
    let guard = data
        .lock_queue(guild, PlaybackOwner::Free, actor.clone())
        .await?;
    let (taken, marks) = match image {
        None => (queue::lift(&guard, owner).await, None),
        Some(locked) => {
            let (copied, marks) = queue::copy_undoably(&guard, owner, locked).await;
            (copied, Some(marks))
        },
    };
    drop(guard);

    let before = (**slot).clone();
    let parked = match slot.park(taken.songs.clone()) {
        Ok(()) => slot.commit().await,
        Err(refused) => Err(refused.into()),
    };
    if let Err(error) = parked {
        **slot = before;
        let guard = data.lock_queue_to_undo(guild, actor).await;
        let put_back = match marks {
            Some(marks) => {
                queue::unmark(&guard, owner, marks).await;
                PutDown::default()
            },
            None => queue::put_down(&guard, owner, &label, &taken.songs).await,
        };
        return Err(Box::new(MoveFailed {
            error,
            put_back,
            stayed: taken.stayed,
            parked: false,
        }));
    }
    Ok(Moved {
        songs: taken.songs.len(),
        stayed: taken.stayed,
    })
}

/// Put the parked queue of the slot into `guild`, where it is then active. The
/// owner's image there is ended once that is committed. 🔑 The caller looks up
/// what `loading` holds: a place dropped unfilled is given up.
///
/// A failed commit removes what was put down, a song that had started to play
/// included.
///
/// # Errors
///
/// Nothing changed: the slot is active or has no songs, there is a game in
/// `guild`, or the shelf could not be committed.
pub async fn load(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    guild: GuildId,
) -> Result<PutDown, CrackedError> {
    if active_in(slot).is_some() {
        return Err(SlotBusy.into());
    }
    let owner = slot.owner();
    let label = label(slot);
    let guard = data
        .lock_queue(guild, PlaybackOwner::Free, actor.clone())
        .await?;
    let before = (**slot).clone();
    let songs = slot.take(guild)?;
    let put = queue::put_down(&guard, owner, &label, &songs).await;
    drop(guard);

    let committed = slot.commit().await;
    let guard = data.lock_queue_to_undo(guild, actor).await;
    if let Err(error) = committed {
        **slot = before;
        queue::take_back(&guard, owner, &put.added).await;
        return Err(error);
    }
    queue::end_image(&guard, owner).await;
    Ok(put)
}

/// Bring the slot's queue to `guild`: saved from where it is active, then
/// loaded. Already active there, or used up by the save, it puts nothing down.
///
/// # Errors
///
/// As [`save`] and [`load`]. If only the load fails, the queue stays parked.
pub async fn move_to(
    data: &MusicData,
    slot: &mut SlotGuard,
    actor: Actor,
    guild: GuildId,
    image: Option<bool>,
) -> Result<MovedTo, Box<MoveFailed>> {
    // Asked first, so that a game there changes nothing anywhere.
    if data.playback_owner(guild) != PlaybackOwner::Free {
        return Err(CrackedError::GameInProgress.into());
    }
    let mut saved = None;
    match active_in(slot) {
        Some(from) if from == guild => return Ok(MovedTo::default()),
        Some(_) => {
            let moving = slot.slot().map(|queue| queue.id);
            let moved = save(data, slot, actor.clone(), image).await?;
            // Used up: the queue now in the slot is another one.
            if slot.slot().map(|queue| queue.id) != moving {
                return Ok(MovedTo {
                    put: PutDown::default(),
                    stayed: moved.stayed,
                });
            }
            saved = Some(moved);
        },
        None => {},
    }
    let stayed = saved.map_or(0, |moved| moved.stayed);
    match load(data, slot, actor, guild).await {
        Ok(put) => Ok(MovedTo { put, stayed }),
        Err(error) => Err(Box::new(MoveFailed {
            error,
            put_back: PutDown::default(),
            stayed,
            parked: saved.is_some(),
        })),
    }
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
