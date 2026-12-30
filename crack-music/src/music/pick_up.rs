//! Where a song that was part-way through starts again.

use std::time::Duration;

/// Less than this in, and it starts again from the top.
const BARELY: Duration = Duration::from_secs(5);
/// How far before where it was it picks up, so that nothing is missed.
pub const REWIND: Duration = Duration::from_secs(3);
/// With less than this left, there is nothing to pick up.
const NEARLY_DONE: Duration = Duration::from_secs(10);

/// Where a song picks up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickUp {
    /// It had barely started, or has no end to count back from (a live stream).
    FromTheTop,
    /// A little before where it was.
    At(Duration),
    /// Only seconds were left of it.
    Over,
}

/// Where the song that was `position` into its `duration` starts again.
#[must_use]
pub fn resume_point(position: Duration, duration: Option<Duration>) -> PickUp {
    // Some sources say zero for a length they do not know.
    let Some(duration) = duration.filter(|d| !d.is_zero()) else {
        return PickUp::FromTheTop;
    };
    if position < BARELY {
        PickUp::FromTheTop
    } else if duration.saturating_sub(position) < NEARLY_DONE {
        PickUp::Over
    } else {
        PickUp::At(position.saturating_sub(REWIND))
    }
}

#[cfg(test)]
mod tests {
    use super::{resume_point, PickUp};
    use std::time::Duration;

    #[test]
    fn where_a_song_picks_up() {
        let ms = Duration::from_millis;
        let s = Duration::from_secs;
        let long = Some(s(200));
        for (position, duration, want) in [
            (s(0), long, PickUp::FromTheTop),
            (ms(4_999), long, PickUp::FromTheTop),
            (s(5), long, PickUp::At(s(2))),
            (s(61), long, PickUp::At(s(58))),
            (s(190), long, PickUp::At(s(187))),
            (ms(190_001), long, PickUp::Over),
            (s(200), long, PickUp::Over),
            (s(500), long, PickUp::Over),
            (s(100), None, PickUp::FromTheTop),
            (s(100), Some(s(0)), PickUp::FromTheTop),
            (s(2), Some(s(8)), PickUp::FromTheTop),
            (s(6), Some(s(12)), PickUp::Over),
        ] {
            assert_eq!(
                resume_point(position, duration),
                want,
                "{position:?} of {duration:?}"
            );
        }
    }
}
