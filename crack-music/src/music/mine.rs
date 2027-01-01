//! What somebody does with their own queues besides playing them. Every one
//! settles the shelf first, holds it for the change and no longer, and leaves
//! the write to a task.
//!
//! What names a server answers with it, so that its queue message can be
//! brought up to date.

use crate::music::{
    audit::Actor,
    door, moves,
    policy::{self, Playing},
    queue,
    shelf::{PersonQueue, Shelf, SlotGuard, Whereabouts},
    MusicData, PlaybackOwner,
};
use crate::saved_song::SavedSong;
use crack_common::{errors::CrackedError, messages::myqueue_choice};
use serenity::all::{GuildId, UserId};
use uuid::Uuid;

/// What [`create`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Created {
    /// There is a new queue in front; `dropped` is what fell off the end.
    Made { dropped: Option<PersonQueue> },
    /// The queue in the slot is active, and nothing changed.
    Playing,
}

/// What [`save`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    /// The queue left `from`.
    Now {
        moved: moves::Moved,
        from: GuildId,
    },
    /// It was not in a server.
    Already,
    /// All it has is a song finishing in `there`.
    Finishing {
        there: GuildId,
    },
    NoQueue,
}

/// What [`switch`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Switched {
    /// `to` is in the slot now. `saved`: the queue that was in use, and the
    /// server it left.
    To {
        to: PersonQueue,
        saved: Option<(moves::Moved, GuildId)>,
    },
    /// That queue is in the slot already.
    Current,
    Unknown,
}

/// What [`remove`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removed {
    Song {
        song: SavedSong,
        from: Option<GuildId>,
    },
    /// The queue has no song with that number.
    NoSuch,
    NoQueue,
}

/// What [`clear`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleared {
    /// `songs` waiting songs are gone: the queue's, which was in `from` if in
    /// a server, and with `copy` also those of its owner's loose image in the
    /// server asked from.
    Gone {
        songs: usize,
        from: Option<GuildId>,
        copy: bool,
    },
    NoQueue,
}

/// `user`'s shelf, held, saying what is true now.
async fn open(data: &MusicData, user: UserId) -> Result<SlotGuard, CrackedError> {
    let mut slot = data.slots.open(user).await?;
    if door::settle(data, &mut slot) {
        slot.keep();
        data.slots.write_later(user);
    }
    Ok(slot)
}

/// Keep what was changed, and have it written.
fn done(data: &MusicData, mut slot: SlotGuard) {
    slot.keep();
    data.slots.write_later(slot.owner());
}

/// The server the slot's queue is active in.
fn active_in(shelf: &Shelf) -> Option<GuildId> {
    match shelf.slot()?.at {
        Whereabouts::Active { guild, .. } => Some(guild),
        Whereabouts::Parked { .. } => None,
    }
}

/// Where the slot's queue may have a song playing: the server it is active in,
/// or where it is finishing one, with that entry.
fn playing_in(shelf: &Shelf) -> Option<(GuildId, Option<Uuid>)> {
    match active_in(shelf) {
        Some(guild) => Some((guild, None)),
        None => shelf.finishing().map(|(guild, entry)| (guild, Some(entry))),
    }
}

/// The song of the slot's queue that is playing and could be taken elsewhere:
/// in the server the queue is active in, where it is the first of its songs, or
/// finishing where the queue left it.
#[must_use]
pub fn playing(data: &MusicData, shelf: &Shelf) -> Option<SavedSong> {
    let (guild, finishing) = playing_in(shelf)?;
    let list = data.queues.existing(guild)?;
    list.playing_song(shelf.owner(), finishing)
}

/// The song of the slot's queue that is playing, as it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlaying {
    pub song: SavedSong,
    /// Whether it is also the first of the songs the shelf lists for the queue.
    pub listed: bool,
}

/// What `/myqueue show` puts first: [`playing`], whatever the song's place, and
/// an upload too.
#[must_use]
pub fn now_playing(data: &MusicData, shelf: &Shelf) -> Option<NowPlaying> {
    let (guild, finishing) = playing_in(shelf)?;
    let list = data.queues.existing(guild)?;
    let (song, listed) = list.shown_playing(shelf.owner(), finishing)?;
    Some(NowPlaying { song, listed })
}

/// The queues as they are now, the slot first.
///
/// # Errors
///
/// The shelf cannot be read, as for every function here.
pub async fn show(data: &MusicData, user: UserId) -> Result<Shelf, CrackedError> {
    Ok((*open(data, user).await?).clone())
}

/// Put a new queue in front. An empty one that is there already is taken for
/// it.
///
/// # Errors
///
/// The shelf cannot be read.
pub async fn create(
    data: &MusicData,
    user: UserId,
    name: Option<String>,
) -> Result<Created, CrackedError> {
    let mut slot = open(data, user).await?;
    if active_in(&slot).is_some() {
        return Ok(Created::Playing);
    }
    // A new queue is in front: what the old one was finishing plays out.
    slot.forget_finishing();
    let empty = slot.slot().filter(|queue| queue.len() == 0).map(|q| q.id);
    let dropped = match empty {
        Some(id) => {
            slot.rename(id, name);
            None
        },
        None => slot.create(name)?.fell_off.pop(),
    };
    done(data, slot);
    Ok(Created::Made { dropped })
}

/// Take the queue out of the server it is in, leaving what the rules say.
///
/// # Errors
///
/// The shelf cannot be read, or there is a game in that server.
pub async fn save(data: &MusicData, user: UserId, actor: Actor) -> Result<Saved, CrackedError> {
    let mut slot = open(data, user).await?;
    let Some(from) = active_in(&slot) else {
        let waiting = slot.slot().map(PersonQueue::len);
        if let (Some((there, _)), Some(0)) = (slot.finishing(), waiting) {
            return Ok(Saved::Finishing { there });
        }
        return Ok(match slot.slot() {
            Some(_) => Saved::Already,
            None => Saved::NoQueue,
        });
    };
    let image = policy::image(&data.rules);
    let moved = moves::park_from_server(data, &mut slot, actor, image, Playing::Comes).await?;
    done(data, slot);
    Ok(Saved::Now { moved, from })
}

/// The most characters Discord takes in a suggestion's label.
const LABEL_CHARS_MAX: usize = 100;

/// `queue` as it is suggested to its owner.
#[must_use]
pub fn choice_label(queue: &PersonQueue) -> String {
    let label = myqueue_choice(queue.name.as_deref(), queue.len());
    label.chars().take(LABEL_CHARS_MAX).collect()
}

/// The queue `which` names: its id, or its name whatever the case, or else the
/// label it was suggested as, which Discord can submit in place of the id.
/// Behind the slot before in it, and the nearer of two.
fn find(shelf: &Shelf, which: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(which.trim()).ok();
    let name = which.trim().to_lowercase();
    let named = |queue: &PersonQueue| {
        Some(queue.id) == id
            || queue
                .name
                .as_ref()
                .is_some_and(|n| n.to_lowercase() == name)
    };
    let labelled = |queue: &PersonQueue| choice_label(queue).trim() == which.trim();
    let first = |is: &dyn Fn(&PersonQueue) -> bool| {
        let behind = shelf.queues().skip(1).find(|q| is(q));
        behind
            .or_else(|| shelf.queues().find(|q| is(q)))
            .map(|q| q.id)
    };
    first(&named).or_else(|| first(&labelled))
}

/// Bring a queue that waits behind to the slot, saving the one in use first.
///
/// # Errors
///
/// The shelf cannot be read, or the queue in use is in a server with a game.
pub async fn switch(
    data: &MusicData,
    user: UserId,
    actor: Actor,
    which: &str,
) -> Result<Switched, CrackedError> {
    let mut slot = open(data, user).await?;
    let Some(id) = find(&slot, which) else {
        return Ok(Switched::Unknown);
    };
    if slot.slot().map(|queue| queue.id) == Some(id) {
        return Ok(Switched::Current);
    }
    let saved = match active_in(&slot) {
        Some(from) => {
            let image = policy::image(&data.rules);
            let park = moves::park_from_server(data, &mut slot, actor, image, Playing::Comes);
            Some((park.await?, from))
        },
        None => None,
    };
    slot.switch(id)?;
    let to = slot.slot().cloned();
    done(data, slot);
    Ok(to.map_or(Switched::Unknown, |to| Switched::To { to, saved }))
}

/// Name the slot's queue. `false`: there is none.
///
/// # Errors
///
/// The shelf cannot be read.
pub async fn rename(data: &MusicData, user: UserId, name: String) -> Result<bool, CrackedError> {
    let mut slot = open(data, user).await?;
    let Some(id) = slot.slot().map(|queue| queue.id) else {
        return Ok(false);
    };
    slot.rename(id, Some(name));
    done(data, slot);
    Ok(true)
}

/// Remove one waiting song of the slot's queue: `number` counts from 1 in the
/// order [`show`] lists them.
///
/// # Errors
///
/// The shelf cannot be read, or the queue is in a server with a game.
pub async fn remove(
    data: &MusicData,
    user: UserId,
    actor: Actor,
    number: usize,
) -> Result<Removed, CrackedError> {
    let mut slot = open(data, user).await?;
    let Some(at) = number.checked_sub(1) else {
        return Ok(Removed::NoSuch);
    };
    let asked = slot.slot().map(|queue| queue.id);
    // The playing song has no number. Should the bot leave before the lease is
    // had, it is saved first, and the numbers are one further on.
    let unnumbered = usize::from(playing(data, &slot).is_some() && active_in(&slot).is_some());
    let mut skip = 0;
    if let Some(guild) = active_in(&slot) {
        let guard = data.lock_queue(guild, PlaybackOwner::Free, actor).await?;
        // The bot may have left while the lease was waited for: the songs are
        // on the shelf then, and are removed there.
        if door::take_left(data, &mut slot).is_none() {
            let waiting = guard.queue().own_waiting(user);
            let listed = waiting
                .into_iter()
                .filter_map(|(entry, song)| Some((entry, song?)));
            let Some((entry, song)) = listed.into_iter().nth(at) else {
                return Ok(Removed::NoSuch);
            };
            queue::remove_by_id(&guard, entry).await;
            drop(guard);
            door::settle(data, &mut slot);
            done(data, slot);
            return Ok(Removed::Song {
                song,
                from: Some(guild),
            });
        }
        skip = unnumbered;
    }
    let Some(front) = slot.slot() else {
        return Ok(Removed::NoQueue);
    };
    // The number is of the queue that was asked about, not one behind it.
    if Some(front.id) != asked {
        return Ok(Removed::NoSuch);
    }
    let Whereabouts::Parked { songs, .. } = &front.at else {
        return Ok(Removed::NoSuch);
    };
    let at = at + skip;
    let (id, Some(song)) = (front.id, songs.get(at).cloned()) else {
        return Ok(Removed::NoSuch);
    };
    slot.remove(id, at, &song)?;
    done(data, slot);
    Ok(Removed::Song { song, from: None })
}

/// Destroy the slot's queue, its waiting songs in a server included, whatever
/// the sticky setting, and end `user`'s loose image in `here`. A locked image
/// stays, as does one in another server. The song that is playing goes on.
///
/// # Errors
///
/// The shelf cannot be read, or the queue is in a server with a game.
pub async fn clear(
    data: &MusicData,
    user: UserId,
    actor: Actor,
    here: GuildId,
) -> Result<Cleared, CrackedError> {
    let mut slot = open(data, user).await?;
    let copy_here = data
        .queues
        .existing(here)
        .is_some_and(|queue| queue.has_loose_image(user));
    let front = slot.slot().map(|queue| (queue.id, queue.len()));
    let from = active_in(&slot);
    // The playing song is not among those that go.
    let playing = from.and_then(|_| playing(data, &slot));
    let mut songs = front.map_or(0, |(_, songs)| songs);
    // What the queue had, to tell its copy by.
    let mut had = match slot.slot().map(|queue| &queue.at) {
        Some(Whereabouts::Parked { songs, .. }) => songs.clone(),
        Some(Whereabouts::Active { last, .. }) => last.clone(),
        None => Vec::new(),
    };
    if let Some((id, _)) = front {
        if let Some(guild) = from {
            let guard = data
                .lock_queue(guild, PlaybackOwner::Free, actor.clone())
                .await?;
            let room = guard.room().await;
            // The bot may have left while the lease was waited for.
            if let Some(parked) = door::take_left(data, &mut slot) {
                songs = parked;
            } else {
                let lifted = queue::lift_in(&guard, room, user, Playing::Finishes);
                songs = lifted.songs.len();
                had.extend(lifted.songs);
                had.extend(playing);
                // Uploads cannot be lifted out, and go all the same.
                for (entry, _) in guard.queue().own_waiting(user) {
                    songs += usize::from(queue::remove_by_id(&guard, entry).await);
                }
            }
        }
        slot.destroy(id);
        done(data, slot);
    } else {
        drop(slot);
    }
    let mut copied = 0;
    let mut beside = 0;
    if copy_here {
        match data.lock_queue(here, PlaybackOwner::Free, actor).await {
            Ok(guard) => {
                let room = guard.room().await;
                let copy = guard.queue().loose_image_songs(user);
                copied = queue::end_loose_image_in(&guard, room, user);
                let of_the_queue = copy
                    .iter()
                    .filter(|song| had.iter().any(|it| it.same_song(song)))
                    .count();
                beside = copied.saturating_sub(of_the_queue);
            },
            // The queue is gone by now, and that is what is told.
            Err(error) if front.is_some() => {
                tracing::warn!(%user, %here, %error, "a copy was not cleared");
            },
            Err(error) => return Err(error),
        }
    }
    if front.is_none() && copied == 0 {
        return Ok(Cleared::NoQueue);
    }
    Ok(Cleared::Gone {
        songs: songs + beside,
        from,
        copy: copied > 0,
    })
}
