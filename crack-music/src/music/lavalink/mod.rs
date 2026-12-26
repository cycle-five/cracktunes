//! Lavalink as a second player beside songbird, chosen per track (#398, part 2).
//!
//! A Lavalink node plays a track for us: it loads the link (YouTube through
//! its plugin, signed in and behind its own proxy where it is set up so),
//! and sends the audio into the guild's voice session, which songbird lends
//! it for as long as it plays. The queue does not change: [`RoutedPlayer`]
//! is the guild's one `Player`, and decides per track.
//!
//! Configured from the environment, read once:
//!
//! | variable | meaning |
//! |---|---|
//! | `LAVALINK_HOST` | the node's host; unset means no Lavalink at all |
//! | `LAVALINK_PORT` | default `2333` |
//! | `LAVALINK_PASSWORD` | the node's password (a secret) |
//! | `LAVALINK_SECURE` | `true` for `https`/`wss` |
//! | `LAVALINK_ROUTE` | `fallback` (default), `all` or `off`; see [`Route`] |

pub mod find;
pub mod model;
pub mod node;
pub mod player;
pub mod rescue;
pub mod router;

pub use node::{Node, NodeApi, NodeConfig, NodePassword};
pub use player::{LavalinkPlayer, SessionLender};
pub use router::{Borrower, RoutedPlayer};

use crate::music::{
    player::{Player, PlayerFactory},
    songbird_player::SongbirdPlayer,
    voice::Voices,
};
use serenity::all::UserId;
use std::sync::{Arc, OnceLock};

/// Which tracks Lavalink plays when its node is connected. Whatever the
/// route, a track meant for Lavalink plays on songbird while the node is down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Route {
    /// Never Lavalink.
    Off,
    /// songbird plays every track; a track songbird cannot start is played
    /// again on Lavalink, once, and the next track is songbird's again.
    #[default]
    Fallback,
    /// Everything plays on Lavalink, for testing the node; songbird's
    /// failures do not fall back.
    All,
}

impl std::str::FromStr for Route {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" => Ok(Self::Off),
            "fallback" | "" => Ok(Self::Fallback),
            "all" => Ok(Self::All),
            other => Err(format!(
                "LAVALINK_ROUTE must be fallback, off or all, not {other:?}"
            )),
        }
    }
}

/// The node and route the environment configures.
#[derive(Debug, Clone)]
pub struct LavalinkSettings {
    pub node: NodeConfig,
    pub route: Route,
}

/// The settings `env` (a lookup like `std::env::var`) gives; `None` when no
/// host is set. A bad port or route is logged and its default used.
pub fn settings_from(env: impl Fn(&str) -> Option<String>) -> Option<LavalinkSettings> {
    let host = env("LAVALINK_HOST").filter(|h| !h.trim().is_empty())?;
    let port = match env("LAVALINK_PORT") {
        None => 2333,
        Some(port) => port.trim().parse().unwrap_or_else(|_| {
            tracing::warn!("LAVALINK_PORT is not a port; using 2333");
            2333
        }),
    };
    let route = env("LAVALINK_ROUTE").map_or(Ok(Route::default()), |r| r.parse());
    let route = route.unwrap_or_else(|error| {
        tracing::warn!("{error}; using fallback");
        Route::default()
    });
    let secure = env("LAVALINK_SECURE")
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    Some(LavalinkSettings {
        node: NodeConfig {
            host: host.trim().to_owned(),
            port,
            secure,
            password: NodePassword::new(env("LAVALINK_PASSWORD").unwrap_or_default()),
        },
        route,
    })
}

static NODE: OnceLock<Option<(Arc<Node>, Route)>> = OnceLock::new();

/// The process's node and route, from the environment on first use; `None`
/// when Lavalink is not configured or its route is `off`.
pub fn configured(http: &reqwest::Client) -> Option<(Arc<Node>, Route)> {
    NODE.get_or_init(|| {
        let settings = settings_from(|key| std::env::var(key).ok())?;
        if settings.route == Route::Off {
            tracing::info!("Lavalink is configured but its route is off");
            return None;
        }
        tracing::info!(
            host = %settings.node.host,
            port = settings.node.port,
            route = ?settings.route,
            "playing through Lavalink"
        );
        Some((
            Arc::new(Node::new(settings.node, http.clone())),
            settings.route,
        ))
    })
    .clone()
}

/// The process's node and route if [`configured`] has already set them up
/// (the player factory does, at startup) and Lavalink is on; never starts it.
#[must_use]
pub fn active() -> Option<(Arc<Node>, Route)> {
    NODE.get().cloned().flatten()
}

/// Connect the configured node's websocket as the bot `user`, once. Does
/// nothing when Lavalink is not configured.
pub fn start(user: UserId) {
    if let Some(Some((node, _))) = NODE.get() {
        node.start(user);
    }
}

/// Every guild's player: a [`RoutedPlayer`] over songbird and Lavalink when
/// a node is configured, else songbird alone.
#[must_use]
pub fn player_factory(voices: Voices, http: reqwest::Client) -> PlayerFactory {
    let Some((node, route)) = configured(&http) else {
        return SongbirdPlayer::factory(voices, http);
    };
    Arc::new(move |guild, events| {
        let voice = voices.of(guild);
        let (http, node) = (http.clone(), node.clone());
        let songbird_voice = voice.clone();
        let router: Arc<dyn Player> = RoutedPlayer::new(
            route,
            move |tx| SongbirdPlayer::for_voice(songbird_voice, http, tx) as Arc<dyn Player>,
            move |tx| LavalinkPlayer::new(guild, node, Arc::new(voice), tx) as Arc<dyn Borrower>,
            events,
        );
        router
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn settings(pairs: &[(&str, &str)]) -> Option<LavalinkSettings> {
        let env: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        settings_from(|key| env.get(key).cloned())
    }

    #[test]
    fn no_host_means_no_lavalink() {
        assert!(settings(&[]).is_none());
        assert!(settings(&[("LAVALINK_HOST", " ")]).is_none());
    }

    #[test]
    fn defaults_and_overrides() {
        let plain = settings(&[("LAVALINK_HOST", "lavalink")]).expect("settings");
        assert_eq!(plain.node.port, 2333);
        assert!(!plain.node.secure);
        assert_eq!(plain.route, Route::Fallback);
        let set = settings(&[
            ("LAVALINK_HOST", "node.example"),
            ("LAVALINK_PORT", "443"),
            ("LAVALINK_SECURE", "true"),
            ("LAVALINK_ROUTE", "All"),
            ("LAVALINK_PASSWORD", "hunter2"),
        ])
        .expect("settings");
        assert_eq!(set.node.port, 443);
        assert!(set.node.secure);
        assert_eq!(set.route, Route::All);
        assert!(!format!("{set:?}").contains("hunter2"));
    }

    #[test]
    fn a_bad_route_or_port_falls_back_to_the_default() {
        let bad = settings(&[
            ("LAVALINK_HOST", "lavalink"),
            ("LAVALINK_PORT", "many"),
            ("LAVALINK_ROUTE", "sometimes"),
        ])
        .expect("settings");
        assert_eq!(bad.node.port, 2333);
        assert_eq!(bad.route, Route::Fallback);
    }
}
