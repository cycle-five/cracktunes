//! Queueing a link songbird could not resolve, to play on the Lavalink node.
//!
//! A fresh age-gated `/play <link>` fails in both of the bot's resolvers, so
//! no queue entry exists for the router's per-track retry to move. This asks
//! the node to load the link instead, and builds the entry from what the node
//! says about it. The entry carries [`PlayLink::Lavalink`], so the router
//! starts it on the node at once and songbird is never tried.

use super::{node::NodeApi, Route};
use crate::music::{
    player::{PlayLink, PlaySource},
    queue::TrackReadyData,
};
use crack_types::NewAuxMetadata;
use serenity::all::UserId;
use songbird::input::AuxMetadata;
use std::time::Duration;

/// The entry for `url`, as the node describes it.
///
/// # Errors
/// Why the node cannot take it, in words for the log (never a secret): the
/// route is off, the node is not connected, or its load failed or found
/// nothing. The caller keeps its own, original error for the user.
pub async fn rescue(
    node: &dyn NodeApi,
    route: Route,
    url: &str,
    user_id: Option<UserId>,
    username: Option<String>,
) -> Result<TrackReadyData, String> {
    if route == Route::Off {
        return Err("the Lavalink route is off".to_owned());
    }
    if !node.ready() {
        return Err("the Lavalink node is not connected".to_owned());
    }
    let track = node
        .load(url)
        .await
        .map_err(|e| e.to_string())?
        .into_track()?;
    let info = track.info;
    let source_url = info
        .uri
        .filter(|u| u.starts_with("http"))
        .unwrap_or_else(|| url.to_owned());
    let metadata = AuxMetadata {
        title: Some(info.title),
        artist: Some(info.author.clone()),
        channel: Some(info.author),
        duration: (!info.is_stream).then(|| Duration::from_millis(info.length)),
        thumbnail: info.artwork_url,
        source_url: Some(source_url.clone()),
        ..AuxMetadata::default()
    };
    tracing::info!(
        video = %info.identifier,
        "could not resolve the link; queued it to play on Lavalink"
    );
    Ok(TrackReadyData {
        source: PlaySource {
            link: PlayLink::Lavalink(source_url),
            warm: None,
        },
        metadata: NewAuxMetadata(metadata),
        user_id,
        username,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::lavalink::{
        model::{Empty, Exception, LoadResult, Severity, Track, TrackInfo, UserData},
        node::{NodeError, NodeEvent, Subscription},
    };
    use serenity::all::GuildId;
    use serenity::async_trait;
    use std::sync::Mutex;
    use tokio::sync::mpsc::UnboundedReceiver;

    const URL: &str = "https://www.youtube.com/watch?v=gated000001";

    struct Loader {
        ready: bool,
        answer: Mutex<Option<Result<LoadResult, NodeError>>>,
        asked: Mutex<Vec<String>>,
    }

    impl Loader {
        fn new(ready: bool, answer: Result<LoadResult, NodeError>) -> Self {
            Self {
                ready,
                answer: Mutex::new(Some(answer)),
                asked: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl NodeApi for Loader {
        fn ready(&self) -> bool {
            self.ready
        }
        async fn load(&self, identifier: &str) -> Result<LoadResult, NodeError> {
            self.asked.lock().unwrap().push(identifier.to_owned());
            self.answer.lock().unwrap().take().expect("one load")
        }
        async fn update(
            &self,
            _: GuildId,
            _: &crate::music::lavalink::model::PlayerUpdate,
        ) -> Result<(), NodeError> {
            unreachable!("rescue only loads")
        }
        async fn player(
            &self,
            _: GuildId,
        ) -> Result<crate::music::lavalink::model::PlayerInfo, NodeError> {
            unreachable!("rescue only loads")
        }
        async fn destroy(&self, _: GuildId) -> Result<(), NodeError> {
            unreachable!("rescue only loads")
        }
        fn subscribe(&self, _: GuildId) -> (Subscription, UnboundedReceiver<NodeEvent>) {
            unreachable!("rescue only loads")
        }
        fn unsubscribe(&self, _: GuildId, _: Subscription) {}
    }

    fn loaded() -> LoadResult {
        LoadResult::Track(Track {
            encoded: "enc".into(),
            info: TrackInfo {
                identifier: "gated000001".into(),
                is_seekable: true,
                author: "An Artist".into(),
                length: 215_000,
                is_stream: false,
                title: "A Gated Song".into(),
                uri: Some(URL.into()),
                artwork_url: Some("https://i.ytimg.com/vi/gated000001/hq.jpg".into()),
                source_name: "youtube".into(),
            },
            user_data: UserData::default(),
        })
    }

    #[tokio::test]
    async fn a_loaded_track_becomes_an_entry_that_plays_on_lavalink() {
        let node = Loader::new(true, Ok(loaded()));
        let ready = rescue(&node, Route::Fallback, URL, Some(UserId::new(7)), None)
            .await
            .expect("rescued");
        assert_eq!(node.asked.lock().unwrap().as_slice(), [URL]);
        assert_eq!(ready.source.link, PlayLink::Lavalink(URL.to_owned()));
        assert!(ready.source.warm.is_none());
        let NewAuxMetadata(meta) = ready.metadata;
        assert_eq!(meta.title.as_deref(), Some("A Gated Song"));
        assert_eq!(meta.artist.as_deref(), Some("An Artist"));
        assert_eq!(meta.duration, Some(Duration::from_secs(215)));
        assert_eq!(
            meta.thumbnail.as_deref(),
            Some("https://i.ytimg.com/vi/gated000001/hq.jpg")
        );
        assert_eq!(meta.source_url.as_deref(), Some(URL));
        assert_eq!(ready.user_id, Some(UserId::new(7)));
    }

    #[tokio::test]
    async fn a_node_that_cannot_take_it_is_an_error_without_a_load() {
        let off = Loader::new(true, Ok(loaded()));
        assert!(rescue(&off, Route::Off, URL, None, None).await.is_err());
        assert!(off.asked.lock().unwrap().is_empty());
        let down = Loader::new(false, Ok(loaded()));
        assert!(rescue(&down, Route::Fallback, URL, None, None)
            .await
            .is_err());
        assert!(down.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_or_empty_load_is_an_error() {
        let gated = Loader::new(
            true,
            Ok(LoadResult::Error(Exception {
                message: Some("This video requires login.".into()),
                severity: Severity::Common,
                cause: None,
            })),
        );
        let error = rescue(&gated, Route::Fallback, URL, None, None)
            .await
            .err()
            .expect("an error");
        assert!(error.contains("requires login"), "{error}");
        let empty = Loader::new(true, Ok(LoadResult::Empty(Empty {})));
        assert!(rescue(&empty, Route::Fallback, URL, None, None)
            .await
            .is_err());
        let refused = Loader::new(true, Err(NodeError::NotReady));
        assert!(rescue(&refused, Route::Fallback, URL, None, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_stream_has_no_duration() {
        let LoadResult::Track(mut track) = loaded() else {
            unreachable!()
        };
        track.info.is_stream = true;
        let node = Loader::new(true, Ok(LoadResult::Track(track)));
        let ready = rescue(&node, Route::All, URL, None, None)
            .await
            .expect("rescued");
        assert_eq!(ready.metadata.0.duration, None);
    }
}
