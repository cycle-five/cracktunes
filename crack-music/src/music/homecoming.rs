//! A restart's two ends for people's queues: putting their shelves away before
//! it ([`stand_down`]), and agreeing with them after it on what goes back into
//! a server's list ([`hold`]), so that each song comes back once.
//!
//! # Lock order
//!
//! [`Homecoming`] holds several shelves at once, then the server's lease. That
//! cannot deadlock: only a homecoming holds more than one, and takes them in
//! the order of their owners' ids; who else holds a shelf waits for no other;
//! and no shelf is waited for under a lease. Every first read is done before,
//! with no shelf held.

use crate::music::{
    door,
    shelf::{SlotGuard, Whereabouts},
    MusicData, PlaybackOwner, QueueGuard,
};
use futures::future::join_all;
use serenity::all::UserId;
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

/// How long one shelf is waited for. Its owner's songs do without it then.
const HOLD_LIMIT: Duration = Duration::from_secs(10);

/// What the list written down says of one person's waiting songs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Was {
    /// They were their queue with this id.
    Queue(Uuid),
    /// Nothing is said.
    Unsaid,
    /// It could not be told; their shelf has them.
    Unknown,
    /// They were in no queue that was active there.
    Beside,
}

/// What becomes of those songs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goes {
    /// Back into the list, as theirs.
    Back,
    /// Back as a loose image: their queue is something else by now.
    Image,
    /// Not into the list: their shelf or the list has them already.
    Not,
}

/// The shelves of those whose songs are about to go back into a list, held.
///
/// Ask [`Self::goes`] for each under the server's lease before adding
/// anything, add, then call [`Self::done`] under the same lease. Dropped
/// without that, it changes no shelf.
pub struct Homecoming {
    data: MusicData,
    held: BTreeMap<UserId, SlotGuard>,
}

/// Read `user`'s shelf into memory, holding nothing afterwards.
async fn read(data: &MusicData, user: UserId) {
    // Twice: many servers resume at once, and the store may be busy.
    for attempt in 1..=2 {
        data.slots.forget_failed_read(user);
        match tokio::time::timeout(HOLD_LIMIT, data.slots.open(user)).await {
            Ok(Ok(_)) => return,
            Ok(Err(error)) => tracing::warn!(%user, attempt, %error, "a shelf cannot be read"),
            Err(late) => tracing::warn!(%user, attempt, %late, "a shelf stays held"),
        }
    }
}

/// Hold the shelves of `owners`, those that can be had.
pub async fn hold(data: &MusicData, owners: &[(UserId, Was)]) -> Homecoming {
    let mut held = BTreeMap::new();
    if data.slots.available() {
        let mut wanted: Vec<UserId> = owners
            .iter()
            .filter(|(_, was)| matches!(was, Was::Queue(_) | Was::Unsaid))
            .map(|(user, _)| *user)
            .collect();
        // 🪤 The order the locks are taken in.
        wanted.sort_unstable();
        wanted.dedup();
        join_all(wanted.iter().map(|&user| read(data, user))).await;
        for user in wanted {
            match tokio::time::timeout(HOLD_LIMIT, data.slots.open_loaded(user)).await {
                Ok(Some(slot)) => {
                    held.insert(user, slot);
                },
                Ok(None) => {},
                Err(late) => tracing::warn!(%user, %late, "a shelf stays held"),
            }
        }
    }
    Homecoming {
        data: data.clone(),
        held,
    }
}

impl Homecoming {
    /// What becomes of `owner`'s waiting songs in the server of `guard`. Their
    /// queue is made active there when they go back as theirs; nothing is kept
    /// before [`Self::done`].
    pub fn goes(&mut self, guard: &QueueGuard, owner: UserId, was: Was) -> Goes {
        if !self.data.slots.available() {
            return Goes::Back;
        }
        match was {
            Was::Beside => return Goes::Image,
            Was::Unknown => return Goes::Not,
            Was::Queue(_) | Was::Unsaid => {},
        }
        let Some(slot) = self.held.get_mut(&owner) else {
            return match was {
                Was::Unsaid => Goes::Image,
                _ => {
                    tracing::warn!(%owner, "a queue stays parked: its shelf could not be had");
                    Goes::Not
                },
            };
        };
        // What changed since the list was written down.
        if door::settle(&self.data, slot) {
            slot.keep();
        }
        let here = guard.guild_id();
        let Was::Queue(id) = was else {
            return match slot.restart(here) {
                Ok(_) => Goes::Back,
                Err(_) => Goes::Image,
            };
        };
        let active_here = slot.slot().is_some_and(|queue| {
            queue.id == id && matches!(queue.at, Whereabouts::Active { guild, .. } if guild == here)
        });
        // Active here and settled: the list has its songs already.
        if active_here {
            return Goes::Not;
        }
        if slot.reactivate(id, here) {
            return Goes::Back;
        }
        // A queue the store never had, or had only with nothing waiting, is
        // nowhere else.
        let missing = !slot.queues().any(|queue| queue.id == id);
        if missing && slot.restart(here).is_ok() {
            return Goes::Back;
        }
        Goes::Not
    }

    /// The songs are in the list of `guard`: keep the queues that are active
    /// there, and let every shelf go.
    pub fn done(self, guard: &QueueGuard) {
        let here = guard.guild_id();
        let list = guard.queue();
        for (owner, mut slot) in self.held {
            let active_here = matches!(
                slot.slot().map(|queue| &queue.at),
                Some(Whereabouts::Active { guild, .. }) if *guild == here
            );
            // With nothing of theirs in the list, the shelf stays as it was.
            // Settling also saves from a list the bot has left meanwhile.
            if active_here && list.own_songs(owner).is_some() {
                door::settle(&self.data, &mut slot);
                slot.keep();
            }
            drop(slot);
            self.data.slots.write_later(owner);
        }
    }
}

/// Before the process ends: stop the clock, note what every active queue has
/// left, and write the shelves. A shelf that is held is not noted; what was
/// last kept of it is written.
///
/// The noting is done before the first wait, so a caller may bound the whole.
pub async fn stand_down(data: &MusicData) {
    data.slots.stop_the_clock();
    for (user, guild, _) in data.slots.active() {
        // A game has the list: nothing in it says anything about the queue.
        if data.playback_owner(guild) != PlaybackOwner::Free {
            continue;
        }
        let Some(mut slot) = data.slots.try_open(user) else {
            continue;
        };
        let settled = door::settle(data, &mut slot);
        if door::note_places(data, &mut slot) || settled {
            slot.keep();
        }
    }
    data.slots.flush().await;
}

#[cfg(test)]
mod tests {
    use super::{hold, Was};
    use crate::music::{
        ops::test_support::test_music_data,
        shelf::{Shelf, ShelfStore, Slots, StoredQueue, QUEUE_LIMIT},
        MusicData,
    };
    use async_trait::async_trait;
    use crack_common::errors::CrackedError;
    use serenity::all::UserId;
    use std::{sync::Arc, time::Duration};
    use tokio::time::{sleep, Instant};

    const ANN: UserId = UserId::new(100);
    const BOB: UserId = UserId::new(200);
    /// Their first reads take a second.
    const SLOW: [UserId; 2] = [UserId::new(301), UserId::new(302)];

    struct Store;

    #[async_trait]
    impl ShelfStore for Store {
        async fn load(&self, owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
            if SLOW.contains(&owner) {
                sleep(Duration::from_secs(1)).await;
            }
            Ok(Vec::new())
        }

        async fn save(&self, _: &Shelf) -> Result<(), CrackedError> {
            Ok(())
        }
    }

    /// Two that name the same owners in opposite orders both get to wait for
    /// shelves that someone else holds.
    #[tokio::test(start_paused = true)]
    async fn shelves_are_taken_in_one_order_whatever_order_they_are_named_in() {
        let data = MusicData {
            slots: Slots::new(Arc::new(Store), QUEUE_LIMIT),
            ..test_music_data()
        };
        let asked = |names: [UserId; 3]| {
            let data = data.clone();
            tokio::spawn(async move {
                let owners = names.map(|who| (who, Was::Unsaid));
                let held = hold(&data, &owners).await;
                assert_eq!(held.held.len(), 3);
            })
        };
        let began = Instant::now();
        let first = asked([ANN, BOB, SLOW[0]]);
        let second = asked([BOB, ANN, SLOW[1]]);
        // Both have read ANN's and BOB's and wait for their slow one.
        sleep(Duration::from_millis(500)).await;
        let ann = data.slots.open(ANN).await.unwrap();
        let bob = data.slots.open(BOB).await.unwrap();
        sleep(Duration::from_secs(1)).await;
        drop((ann, bob));
        first.await.expect("all three held");
        second.await.expect("all three held");
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "neither waited out"
        );
    }
}
