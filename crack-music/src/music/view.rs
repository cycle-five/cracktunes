//! What the rest of the bot reads of a guild's queue, as plain types. Nothing
//! here names a songbird track type; `music::playing` is where they are read.

use crack_common::failure::FailReason;
use crack_metrics::{FailureReason, MatchFate};
use crack_testing::Matched;
use serde::{Deserialize, Serialize};
use serenity::all::{ChannelId, UserId};
use songbird::input::AuxMetadata;
use std::{collections::HashSet, time::Duration};
use uuid::Uuid;

/// Who queued a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requester {
    /// Autoplay picked it (stored as user id 1, see `requesting_user_to_string`).
    Auto,
    User(UserId),
}

impl Requester {
    /// From the user id as stored on a track: id 1 is autoplay.
    #[must_use]
    pub fn from_stored(user: UserId) -> Self {
        if user.get() == 1 {
            Self::Auto
        } else {
            Self::User(user)
        }
    }
}

/// Whose an entry is, and what may be done with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Standing {
    /// Its requester's, to take with them.
    #[default]
    Own,
    /// Paid for in this room, where it stays.
    Bought,
    /// Part of a copy of someone's queue, left in this server. `locked`: a
    /// moderator stickied it.
    Image { locked: bool },
    /// Nobody's.
    House,
}

/// One queued track.
#[derive(Debug, Clone)]
pub struct QueueEntry {
    pub id: Uuid,
    /// `None`: the track carries none.
    pub meta: Option<AuxMetadata>,
    /// `None`: could not be read.
    pub requester: Option<Requester>,
    /// A place held for a track still being resolved. What it shows comes from
    /// the request: a song its source named has a title, an artist and usually
    /// a length; a link or some words are only a label. See
    /// [`names_a_song`](Self::names_a_song).
    pub pending: bool,
    /// How a search picked this video for a song known only by name, so it may
    /// be the wrong one. `None`: the video itself was asked for.
    pub matched: Option<Matched>,
    pub standing: Standing,
    /// Where in the song to start it; `None`: from the top. `None` again once
    /// it has started there.
    pub start_at: Option<Duration>,
}

impl QueueEntry {
    /// A ready entry: its track is known and can play. A user's is their own;
    /// autoplay's, or one with no requester, is the house's.
    #[must_use]
    pub fn new(id: Uuid, meta: Option<AuxMetadata>, requester: Option<Requester>) -> Self {
        Self {
            id,
            meta,
            requester,
            pending: false,
            matched: None,
            start_at: None,
            standing: match requester {
                Some(Requester::User(_)) => Standing::Own,
                Some(Requester::Auto) | None => Standing::House,
            },
        }
    }

    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.meta.as_ref()?.title.as_deref()
    }

    /// Whether the title is a song's: `false` for a place still loading that is
    /// known only by its label.
    #[must_use]
    pub fn names_a_song(&self) -> bool {
        !self.pending
            || self
                .meta
                .as_ref()
                .is_some_and(|m| m.artist.is_some() || m.duration.is_some())
    }

    #[must_use]
    pub fn url(&self) -> Option<&str> {
        self.meta.as_ref()?.source_url.as_deref()
    }

    #[must_use]
    pub fn duration(&self) -> Option<Duration> {
        self.meta.as_ref()?.duration
    }

    /// Who asked; `Auto` is user id 1, as it is stored.
    #[must_use]
    pub fn requester_id(&self) -> Option<UserId> {
        match self.requester? {
            Requester::Auto => Some(UserId::new(1)),
            Requester::User(u) => Some(u),
        }
    }
}

/// A block as readers see it: what one request queued.
#[derive(Debug, Clone)]
pub struct BlockView {
    pub id: Uuid,
    pub owner: Requester,
    pub label: String,
    /// More tracks may still be added to it.
    pub loading: bool,
    /// The tracks it has played, oldest first.
    pub played: Vec<QueueEntry>,
    /// How many tracks it has played. `played` is trimmed to the queue's
    /// `PLAYED_CAP`; this is not.
    pub played_count: usize,
    /// The summed length of the played tracks whose length is known.
    pub played_time: Duration,
    /// How many played tracks have no known length.
    pub played_unknown: usize,
    /// The ids of the tracks it still holds, in queue order.
    pub remaining: Vec<Uuid>,
}

/// What the current track is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Playback {
    pub position: Duration,
    pub play_time: Duration,
    /// Playing, not paused or stopped.
    pub playing: bool,
    pub paused: bool,
    /// Repeats forever.
    pub looping: bool,
}

/// A guild's queue at one moment.
#[derive(Debug, Clone, Default)]
pub struct QueueView {
    /// The voice channel the bot is in, if any.
    pub channel: Option<ChannelId>,
    /// `entries[0]` is the current track.
    pub entries: Vec<QueueEntry>,
}

impl QueueView {
    #[must_use]
    pub fn current(&self) -> Option<&QueueEntry> {
        self.entries.first()
    }

    #[must_use]
    pub fn upcoming(&self) -> &[QueueEntry] {
        self.entries.get(1..).unwrap_or_default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn ids(&self) -> HashSet<Uuid> {
        self.entries.iter().map(|e| e.id).collect()
    }
}

/// How a track's life ended.
#[derive(Debug, Clone, PartialEq)]
pub enum EndKind {
    /// It ran its course, or was still running when it was reported.
    Finished,
    /// A skip or stop.
    Stopped,
    /// It could not play. `error` is the raw text: it can carry a tool's
    /// stderr, so it belongs in the log, not the channel.
    Failed { reason: FailReason, error: String },
}

/// What a track had done by the time it ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Ending {
    /// How long it actually played.
    pub play_time: Duration,
    /// Where in the track it stopped.
    pub position: Duration,
    pub kind: EndKind,
}

/// What the queue held at the moment, under its lock, a track's end was
/// recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// No entries.
    Nothing,
    /// No entries, but another stopped track's end is still due and will
    /// report: this end decides nothing about the end of the queue.
    Departing,
    /// Only loading entries: nothing is playing.
    Loading,
    /// A ready entry is current.
    Ready,
}

/// One track that ended, with what it was.
#[derive(Debug, Clone)]
pub struct TrackEnded {
    pub entry: QueueEntry,
    pub ending: Ending,
    /// What the queue held when this end was recorded.
    pub left: Left,
    /// Who skipped it, when a person did.
    pub skipped_by: Option<UserId>,
    /// It was taken from the room while playing, with its owner's queue: it
    /// was not skipped.
    pub moved: bool,
}

/// How soon after a song starts a skip by the person who asked for it says
/// that it was the wrong song.
const QUICK_SKIP: Duration = Duration::from_secs(20);

impl TrackEnded {
    /// The link of a video that turned out to be gone (taken down, private,
    /// blocked here), when a search or the match cache picked it. A match that
    /// is only refused for now is still the right one: an age gate, a 403 and
    /// a timeout all pass, or play another way.
    #[must_use]
    pub fn gone(&self) -> Option<&str> {
        self.entry.matched?;
        let EndKind::Failed { error, .. } = &self.ending.kind else {
            return None;
        };
        // "503 Service Unavailable" is the server's trouble, and "Video
        // unavailable. (...) try again later" a rate limit: neither is the
        // video's.
        let text = error.to_ascii_lowercase();
        let passing = [
            "http status",
            "http error",
            "try again later",
            "rate-limit",
            "rate limit",
        ]
        .iter()
        .any(|sign| text.contains(sign));
        let gone = !passing && FailureReason::classify(error) == FailureReason::Unavailable;
        gone.then(|| self.entry.url()).flatten()
    }

    /// For a song a search picked, what its end says of the pick. `None`: no
    /// search picked it, or it could not play, which says nothing of whether
    /// it was the right song.
    #[must_use]
    pub fn match_fate(&self) -> Option<(Matched, MatchFate)> {
        let how = self.entry.matched?;
        if matches!(self.ending.kind, EndKind::Failed { .. }) {
            return None;
        }
        let asked = match self.entry.requester {
            Some(Requester::User(user)) => Some(user),
            Some(Requester::Auto) | None => None,
        };
        let wrong = self.skipped_by.is_some()
            && self.skipped_by == asked
            && self.ending.play_time < QUICK_SKIP;
        let fate = if wrong {
            MatchFate::QuickSkip
        } else {
            MatchFate::Kept
        };
        Some((how, fate))
    }
}

/// The moments of one track a listener can ask to hear about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    Playable,
    Errored,
    Ended,
}

/// One such moment.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackSignal {
    Playable,
    Errored(Ending),
    Ended(Ending),
}

/// A track listener's answer: keep listening, or stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watch {
    Keep,
    Cancel,
}

/// The track has ended, so it can no longer be told anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackGone(pub String);

impl std::fmt::Display for TrackGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the track is gone: {}", self.0)
    }
}

impl std::error::Error for TrackGone {}

/// How a seek of the current track went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekOutcome {
    Done,
    Failed,
    TimedOut,
}

#[cfg(test)]
mod match_fate_tests {
    use super::*;
    use crack_metrics::{MatchGrade, MatchVia};

    const ASKER: UserId = UserId::new(7);
    const PICK: Matched = Matched {
        via: MatchVia::Rusty,
        grade: MatchGrade::Fair,
    };

    /// A searched song `ASKER` queued, skipped by them after `secs`.
    fn skipped_after(secs: u64) -> TrackEnded {
        TrackEnded {
            entry: QueueEntry {
                matched: Some(PICK),
                ..QueueEntry::new(Uuid::new_v4(), None, Some(Requester::User(ASKER)))
            },
            ending: Ending {
                play_time: Duration::from_secs(secs),
                position: Duration::from_secs(secs),
                kind: EndKind::Stopped,
            },
            left: Left::Nothing,
            skipped_by: Some(ASKER),
            moved: false,
        }
    }

    #[test]
    fn a_song_its_asker_skips_within_seconds_looks_like_the_wrong_one() {
        let fate = |ended: TrackEnded| ended.match_fate().map(|(_, fate)| fate);
        assert_eq!(fate(skipped_after(19)), Some(MatchFate::QuickSkip));
        assert_eq!(fate(skipped_after(20)), Some(MatchFate::Kept));

        let someone_else = TrackEnded {
            skipped_by: Some(UserId::new(8)),
            ..skipped_after(3)
        };
        assert_eq!(fate(someone_else), Some(MatchFate::Kept));
        // `/stop`, or the song was three seconds long.
        let nobody = TrackEnded {
            skipped_by: None,
            ..skipped_after(3)
        };
        assert_eq!(fate(nobody), Some(MatchFate::Kept));
    }

    #[test]
    fn autoplays_song_has_no_asker_to_skip_it() {
        let mut picked = skipped_after(3);
        picked.entry.requester = Some(Requester::Auto);
        assert_eq!(picked.match_fate(), Some((PICK, MatchFate::Kept)));
    }

    #[test]
    fn only_a_video_that_is_gone_counts_against_its_match() {
        const URL: &str = "https://www.youtube.com/watch?v=XFkzRNyygfk";
        let failed = |error: &str| {
            let mut ended = skipped_after(0);
            ended.entry.meta = Some(AuxMetadata {
                source_url: Some(URL.to_owned()),
                ..AuxMetadata::default()
            });
            ended.ending.kind = EndKind::Failed {
                reason: FailReason::Open,
                error: format!("runtime error while playing track: input creation [{error}]"),
            };
            ended
        };
        for error in [
            "ERROR: [youtube] XFkzRNyygfk: Video unavailable",
            "ERROR: [youtube] XFkzRNyygfk: Private video. Sign in if you have access",
            "ERROR: [youtube] XFkzRNyygfk: This video has been removed by the uploader",
        ] {
            assert_eq!(failed(error).gone(), Some(URL), "{error}");
        }
        for error in [
            "ERROR: [youtube] XFkzRNyygfk: Sign in to confirm your age",
            "failed with http status code: 403 Forbidden",
            "failed with http status code: 503 Service Unavailable",
            "operation timed out",
            "ERROR: unable to download API page: HTTP Error 503: Service Unavailable",
            "ERROR: [youtube] XFkzRNyygfk: Video unavailable. This content isn't available, \
             try again later. The current session has been rate-limited by YouTube",
        ] {
            assert_eq!(failed(error).gone(), None, "{error}");
        }
        let mut by_link = failed("Video unavailable");
        by_link.entry.matched = None;
        assert_eq!(by_link.gone(), None, "nobody matched it");
        assert_eq!(skipped_after(3).gone(), None);
    }

    #[test]
    fn a_song_nobody_searched_for_or_that_could_not_play_says_nothing() {
        let mut asked_by_link = skipped_after(3);
        asked_by_link.entry.matched = None;
        assert_eq!(asked_by_link.match_fate(), None);

        let mut failed = skipped_after(0);
        failed.ending.kind = EndKind::Failed {
            reason: FailReason::Format,
            error: "no".to_owned(),
        };
        assert_eq!(failed.match_fate(), None);
    }
}
