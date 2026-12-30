//! How far into its song the current entry is, kept by the queue so that it
//! can be read without asking the player.

use crate::music::view::QueueEntry;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

#[derive(Debug)]
pub(super) struct Clock {
    /// The entry it times.
    pub(super) id: Uuid,
    /// The position when it last stopped or was set.
    at: Duration,
    /// Running since; `None` while it stands still.
    since: Option<Instant>,
    length: Option<Duration>,
    /// The place the player was told to start at, until it has been seen there:
    /// before that, what it says of the position is not to be believed.
    pub(super) place: Option<Duration>,
    /// The player has said the track is ready.
    pub(super) playable: bool,
    /// The player was told to start at a place: a failure to get there is
    /// answered by playing from the top.
    pub(super) starting: bool,
}

impl Clock {
    /// Standing where `entry` is to start.
    pub(super) fn new(entry: &QueueEntry) -> Self {
        Self {
            id: entry.id,
            at: entry.start_at.unwrap_or_default(),
            since: None,
            length: entry.duration().filter(|d| !d.is_zero()),
            place: entry.start_at,
            playable: false,
            starting: entry.start_at.is_some(),
        }
    }

    /// With `looping`, the position wraps at the song's end; without, it
    /// stops there.
    pub(super) fn position(&self, looping: bool) -> Duration {
        let ran = self.since.map_or(Duration::ZERO, |since| since.elapsed());
        let position = self.at.saturating_add(ran);
        match self.length {
            Some(length) if looping && position >= length => {
                let into = position.as_nanos() % length.as_nanos();
                Duration::from_nanos(u64::try_from(into).unwrap_or_default())
            },
            Some(length) => position.min(length),
            None => position,
        }
    }

    pub(super) fn run(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }

    pub(super) fn stop(&mut self, looping: bool) {
        self.at = self.position(looping);
        self.since = None;
    }

    /// Move to `to`, running or not as before.
    pub(super) fn set(&mut self, to: Duration) {
        self.at = to;
        if self.since.is_some() {
            self.since = Some(Instant::now());
        }
    }
}
