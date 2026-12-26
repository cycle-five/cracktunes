//! A steady pace for something the whole bot does, such as searching YouTube:
//! a few at once are fine, a stream of them is held to a rate.

use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::time::Instant;

/// Lets `burst` turns through at once, then one every `every`. Turns are given
/// out in the order they are asked for.
pub struct Pace {
    every: Duration,
    burst: u32,
    /// When the next turn would come if no burst were allowed.
    next: Mutex<Option<Instant>>,
}

impl Pace {
    #[must_use]
    pub const fn new(every: Duration, burst: u32) -> Self {
        Self {
            every,
            burst,
            next: Mutex::new(None),
        }
    }

    /// Wait for a turn. A turn taken and then dropped is still used up.
    pub async fn turn(&self) {
        let at = {
            let now = Instant::now();
            // Nothing can panic while it is held.
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            let turn = next.map_or(now, |next| next.max(now));
            *next = Some(turn + self.every);
            // A burst runs this far ahead of the steady pace.
            let ahead = self.every * self.burst.saturating_sub(1);
            turn.checked_sub(ahead).map_or(now, |at| at.max(now))
        };
        tokio::time::sleep_until(at).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY: Duration = Duration::from_millis(100);

    /// How long after the start each of `n` turns came.
    async fn turns(pace: &Pace, n: u32) -> Vec<u128> {
        let began = Instant::now();
        let mut at = Vec::new();
        for _ in 0..n {
            pace.turn().await;
            at.push(began.elapsed().as_millis());
        }
        at
    }

    #[tokio::test(start_paused = true)]
    async fn a_few_go_at_once_and_the_rest_at_the_pace() {
        let pace = Pace::new(EVERY, 3);
        assert_eq!(turns(&pace, 6).await, [0, 0, 0, 100, 200, 300]);
        // Rested, it lets a few through again.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(turns(&pace, 4).await, [0, 0, 0, 100]);
    }

    #[tokio::test(start_paused = true)]
    async fn it_is_one_pace_for_everyone_who_asks() {
        let pace = Pace::new(EVERY, 1);
        let began = Instant::now();
        let ask = || async {
            pace.turn().await;
            began.elapsed().as_millis()
        };
        assert_eq!(tokio::join!(ask(), ask(), ask()), (0, 100, 200));
    }
}
