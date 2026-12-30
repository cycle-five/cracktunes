//! The rules for people's queues: what to do when something happens, from
//! plain facts and settings. Nothing here touches a queue, Discord or the
//! clock; the caller runs what is answered.

use crate::music::shelf::QUEUE_LIMIT;
use serenity::all::UserId;
use std::time::Duration;

/// How long someone may be out of the bot's voice channel and still keep their
/// queue where it is.
const AWAY_AFTER: Duration = Duration::from_secs(120);

/// How long a list the bot has left is kept for a shelf that is held. Its
/// songs not saved by then are lost.
pub const LEFT_FOR: Duration = Duration::from_secs(60);

/// Where a person's slot is, seen from the server they are asking in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotAt {
    /// There is no queue.
    Empty,
    Parked,
    /// Active in this server.
    Here,
    /// Active in another one.
    Elsewhere,
}

/// What to do when songs are asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnAdd {
    /// Add them to the end.
    AddHere,
    /// Start a new queue in front; a parked one moves back.
    StartNew,
    /// Move the queue here, then add them to the end.
    MoveThenAdd,
}

/// What to do when playing is asked for with nothing to add.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnBring {
    /// Resume if paused.
    ResumeHere,
    LoadHere,
    MoveHere,
    /// There is nothing to play.
    Nothing,
}

/// Whether a queue that leaves a server leaves an image there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sticky {
    /// Songs go with their owner.
    Off,
    /// Every queue leaves a loose image.
    Always,
}

impl Sticky {
    /// The `queue_sticky` setting as it was written: `off` or `always`. Unset
    /// or blank is `always`, and so is anything else, with a warning.
    #[must_use]
    pub fn from_setting(raw: Option<&str>) -> Self {
        let value = raw.map_or("", str::trim);
        if value.eq_ignore_ascii_case("off") {
            return Self::Off;
        }
        if !value.is_empty() && !value.eq_ignore_ascii_case("always") {
            tracing::warn!("queue_sticky is `off` or `always`, not `{value}`; using always");
        }
        Self::Always
    }
}

/// How a server's list came to be emptied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emptied {
    /// Somebody's `/clear`, `/stop` or `/leave`.
    ByMember(UserId),
    /// The bot was disconnected or left, or a game started.
    ByItself,
}

/// What becomes of a queue whose server's list is emptied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Park,
    Destroy,
}

/// What becomes of the song of its owner's that is playing, when their queue
/// leaves a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Playing {
    /// The queue is being taken: the song comes along, and the room goes on to
    /// its next one.
    Comes,
    /// The room is ending: it is saved with the rest.
    Saved,
    /// It plays to its end where it is. The queue can still fetch it.
    Finishes,
}

/// The values the rules go by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// How long after someone leaves the voice channel their queue is parked.
    pub away_after: Duration,
    /// How many queues a person has.
    pub limit: usize,
    pub sticky: Sticky,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            away_after: AWAY_AFTER,
            limit: QUEUE_LIMIT,
            sticky: Sticky::Always,
        }
    }
}

/// Songs were asked for.
#[must_use]
pub fn on_add(slot: SlotAt) -> OnAdd {
    match slot {
        SlotAt::Here => OnAdd::AddHere,
        SlotAt::Elsewhere => OnAdd::MoveThenAdd,
        SlotAt::Parked | SlotAt::Empty => OnAdd::StartNew,
    }
}

/// Playing was asked for, with nothing to add.
#[must_use]
pub fn on_bring(slot: SlotAt) -> OnBring {
    match slot {
        SlotAt::Here => OnBring::ResumeHere,
        SlotAt::Elsewhere => OnBring::MoveHere,
        SlotAt::Parked => OnBring::LoadHere,
        SlotAt::Empty => OnBring::Nothing,
    }
}

/// The image a queue leaves where it was: `None`, none; `Some(locked)`.
#[must_use]
pub fn image(rules: &Rules) -> Option<bool> {
    match rules.sticky {
        Sticky::Off => None,
        Sticky::Always => Some(false),
    }
}

/// Whether someone who has been out of the voice channel for `away` has left.
/// `None`: they are not away, or were never there to leave.
#[must_use]
pub fn has_left(rules: &Rules, away: Option<Duration>) -> bool {
    away.is_some_and(|away| away >= rules.away_after)
}

/// What becomes of `owner`'s queue when the list it is in is emptied.
#[must_use]
pub fn on_emptied(how: Emptied, owner: UserId) -> Fate {
    match how {
        Emptied::ByMember(member) if member == owner => Fate::Destroy,
        Emptied::ByMember(_) | Emptied::ByItself => Fate::Park,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        has_left, image, on_add, on_bring, on_emptied, Emptied, Fate, OnAdd, OnBring, Rules,
        SlotAt, Sticky,
    };
    use crate::music::shelf::QUEUE_LIMIT;
    use serenity::all::UserId;
    use std::time::Duration;

    const ME: UserId = UserId::new(7);
    const OTHER: UserId = UserId::new(8);

    #[test]
    fn the_rules_start_at_two_minutes_the_shelf_limit_and_always_sticky() {
        let rules = Rules {
            away_after: Duration::from_secs(120),
            limit: QUEUE_LIMIT,
            sticky: Sticky::Always,
        };
        assert_eq!(Rules::default(), rules);
    }

    /// *Playing*, the column "songs asked for".
    #[test]
    fn songs_asked_for() {
        for (slot, then) in [
            (SlotAt::Here, OnAdd::AddHere),
            (SlotAt::Elsewhere, OnAdd::MoveThenAdd),
            (SlotAt::Parked, OnAdd::StartNew),
            (SlotAt::Empty, OnAdd::StartNew),
        ] {
            assert_eq!(on_add(slot), then, "{slot:?}");
        }
    }

    /// *Playing*, the column "nothing asked for".
    #[test]
    fn nothing_asked_for() {
        for (slot, then) in [
            (SlotAt::Here, OnBring::ResumeHere),
            (SlotAt::Elsewhere, OnBring::MoveHere),
            (SlotAt::Parked, OnBring::LoadHere),
            (SlotAt::Empty, OnBring::Nothing),
        ] {
            assert_eq!(on_bring(slot), then, "{slot:?}");
        }
    }

    #[test]
    fn a_sticky_queue_leaves_a_loose_image() {
        for (sticky, left) in [(Sticky::Off, None), (Sticky::Always, Some(false))] {
            let rules = Rules {
                sticky,
                ..Rules::default()
            };
            assert_eq!(image(&rules), left, "{sticky:?}");
        }
    }

    /// *Leaving*: two minutes after someone leaves, and not before. Somebody
    /// who is back, or was never in the channel, has not left.
    #[test]
    fn someone_has_left_after_two_minutes_away() {
        let secs = |s| Some(Duration::from_secs(s));
        for (away, left) in [
            (None, false),
            (secs(0), false),
            (secs(119), false),
            (secs(120), true),
            (secs(3600), true),
        ] {
            assert_eq!(has_left(&Rules::default(), away), left, "{away:?}");
        }
        let longer = Rules {
            away_after: Duration::from_secs(600),
            ..Rules::default()
        };
        assert!(!has_left(&longer, secs(120)));
        assert!(has_left(&longer, secs(600)));
    }

    /// *Clearing the room*.
    #[test]
    fn only_the_queue_of_whoever_emptied_the_room_is_destroyed() {
        for (how, owner, fate) in [
            (Emptied::ByMember(ME), ME, Fate::Destroy),
            (Emptied::ByMember(ME), OTHER, Fate::Park),
            (Emptied::ByItself, ME, Fate::Park),
            (Emptied::ByItself, OTHER, Fate::Park),
        ] {
            assert_eq!(on_emptied(how, owner), fate, "{how:?} {owner}");
        }
    }

    #[test]
    fn the_sticky_setting_is_off_or_always_and_anything_else_is_always() {
        for (raw, sticky) in [
            (Some("off"), Sticky::Off),
            (Some(" OFF "), Sticky::Off),
            (Some("always"), Sticky::Always),
            (Some("Always"), Sticky::Always),
            (None, Sticky::Always),
            (Some("  "), Sticky::Always),
            (Some("moderators"), Sticky::Always),
            (Some("no"), Sticky::Always),
        ] {
            assert_eq!(Sticky::from_setting(raw), sticky, "{raw:?}");
        }
    }
}
