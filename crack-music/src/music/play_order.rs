//! The order a queue plays in: its storage order (`linear`) or one turn per
//! requester (`round_robin`).

use crate::music::view::Requester;
use std::{collections::VecDeque, fmt, str::FromStr};

/// How a guild's queue picks what plays after the current entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayMode {
    /// Storage order.
    #[default]
    Linear,
    /// Each requester's next track in turn.
    RoundRobin,
}

impl fmt::Display for PlayMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Linear => "linear",
            Self::RoundRobin => "round_robin",
        })
    }
}

/// Not `linear` or `round_robin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownPlayMode(pub String);

impl fmt::Display for UnknownPlayMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown play mode {:?}", self.0)
    }
}

impl std::error::Error for UnknownPlayMode {}

impl FromStr for PlayMode {
    type Err = UnknownPlayMode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "linear" => Ok(Self::Linear),
            "round_robin" => Ok(Self::RoundRobin),
            other => Err(UnknownPlayMode(other.to_string())),
        }
    }
}

/// The environment variable that sets the default play mode.
pub const PLAY_MODE_ENV: &str = "QUEUE_PLAY_MODE";

/// The mode a guild without a setting plays in, from `QUEUE_PLAY_MODE` as
/// `env` reads it. Unset is `linear`; a value that is not a mode is `linear`
/// too, with a warning. Call it once at startup.
#[must_use]
pub fn default_mode_from(env: impl Fn(&str) -> Option<String>) -> PlayMode {
    let Some(raw) = env(PLAY_MODE_ENV) else {
        return PlayMode::default();
    };
    raw.trim()
        .to_ascii_lowercase()
        .parse()
        .unwrap_or_else(|error| {
            tracing::warn!("{PLAY_MODE_ENV}: {error}; using linear");
            PlayMode::default()
        })
}

/// Storage indices in play order. `owners[i]` is the lane owner of storage item i
/// (its block's owner); index 0 is current and always first.
#[must_use]
pub fn play_order(owners: &[Requester], turns: &[Requester], mode: PlayMode) -> Vec<usize> {
    let Some(&current) = owners.first() else {
        return Vec::new();
    };
    if mode == PlayMode::Linear {
        return (0..owners.len()).collect();
    }
    // The ring: owners with a turn, then (defensively) any without one.
    let mut ring: Vec<Requester> = Vec::with_capacity(turns.len());
    for owner in turns.iter().chain(&owners[1..]) {
        if !ring.contains(owner) {
            ring.push(*owner);
        }
    }
    let mut lanes: Vec<VecDeque<usize>> = vec![VecDeque::new(); ring.len()];
    for (index, owner) in owners.iter().enumerate().skip(1) {
        if let Some(lane) = ring.iter().position(|o| o == owner) {
            lanes[lane].push_back(index);
        }
    }
    // The round starts with the owner after the current entry's.
    let start = ring.iter().position(|o| *o == current).map_or(0, |p| p + 1);
    let mut order = Vec::with_capacity(owners.len());
    order.push(0);
    while order.len() < owners.len() {
        for step in 0..ring.len() {
            let lane = (start + step) % ring.len();
            if let Some(next) = lanes[lane].pop_front() {
                order.push(next);
            }
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use serenity::all::UserId;

    const A: Requester = Requester::User(UserId::new(10));
    const B: Requester = Requester::User(UserId::new(20));
    const C: Requester = Requester::User(UserId::new(30));

    fn env_of(value: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
        move |key| {
            assert_eq!(key, PLAY_MODE_ENV);
            value.map(str::to_owned)
        }
    }

    #[test]
    fn the_default_mode_is_linear_when_the_variable_is_unset() {
        assert_eq!(default_mode_from(env_of(None)), PlayMode::Linear);
    }

    #[test]
    fn the_default_mode_reads_round_robin_from_the_variable() {
        assert_eq!(
            default_mode_from(env_of(Some("round_robin"))),
            PlayMode::RoundRobin
        );
        assert_eq!(
            default_mode_from(env_of(Some(" Round_Robin "))),
            PlayMode::RoundRobin
        );
    }

    #[test]
    fn a_default_mode_that_is_not_a_mode_falls_back_to_linear() {
        assert_eq!(default_mode_from(env_of(Some("nope"))), PlayMode::Linear);
        assert_eq!(default_mode_from(env_of(Some(""))), PlayMode::Linear);
    }

    #[test]
    fn linear_is_storage_order() {
        assert_eq!(
            play_order(&[A, B, A, C], &[A, B, C], PlayMode::Linear),
            vec![0, 1, 2, 3]
        );
    }

    #[test]
    fn the_worked_example() {
        // a1 current, a2, a3, b1, c1, c2
        assert_eq!(
            play_order(&[A, A, A, B, C, C], &[A, B, C], PlayMode::RoundRobin),
            vec![0, 3, 4, 1, 5, 2]
        );
    }

    #[test]
    fn after_b1_with_a_late_b2() {
        // b1 current, a2, a3, c1, c2, b2
        assert_eq!(
            play_order(&[B, A, A, C, C, B], &[A, B, C], PlayMode::RoundRobin),
            vec![0, 3, 1, 5, 4, 2]
        );
    }

    #[test]
    fn an_owner_missing_from_turns_goes_last() {
        // C has no turn: it is after everyone who has one.
        assert_eq!(
            play_order(&[A, A, C, B], &[A, B], PlayMode::RoundRobin),
            vec![0, 3, 2, 1]
        );
        assert_eq!(
            play_order(&[A, B, C], &[], PlayMode::RoundRobin),
            vec![0, 1, 2]
        );
        assert!(play_order(&[], &[], PlayMode::RoundRobin).is_empty());
    }

    #[test]
    fn one_owner_is_storage_order() {
        assert_eq!(
            play_order(&[A, A, A, A], &[A], PlayMode::RoundRobin),
            vec![0, 1, 2, 3]
        );
    }

    #[test]
    fn parses_and_prints() {
        assert_eq!("round_robin".parse(), Ok(PlayMode::RoundRobin));
        assert_eq!("linear".parse(), Ok(PlayMode::Linear));
        assert!("shuffled".parse::<PlayMode>().is_err());
        assert_eq!(PlayMode::RoundRobin.to_string(), "round_robin");
        assert_eq!(PlayMode::Linear.to_string(), "linear");
    }
}
