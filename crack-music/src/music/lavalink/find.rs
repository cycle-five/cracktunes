//! Searching through the Lavalink node: the last matcher, for a song neither
//! rusty_ytdl nor yt-dlp could find.
//!
//! The node searches from another address, signed in, and can ask YouTube
//! Music, which lists studio recordings under their own titles. What it finds
//! is an ordinary YouTube link: songbird plays it, and the router moves it to
//! the node if songbird cannot.

use super::{
    model::{LoadResult, Track},
    node::NodeApi,
};
use crack_metrics::MatchVia;
use crack_testing::find::{first, guessed, recognised, SongMatch};
use crack_types::Hint;
use songbird::input::AuxMetadata;
use std::time::Duration;

/// A search of YouTube Music, which has songs and little else.
const MUSIC: &str = "ytmsearch:";
/// A search of YouTube.
const VIDEOS: &str = "ytsearch:";

/// The video for a song its source describes: YouTube Music's best fit, or
/// YouTube's.
///
/// # Errors
/// Why the node has none, in words for the log.
pub async fn song(node: &dyn NodeApi, song: &Hint) -> Result<SongMatch, String> {
    let text = song.search_text();
    let music = match hits(node, MUSIC, &text).await {
        Ok(hits) => hits,
        Err(e) => {
            tracing::warn!("Lavalink could not search YouTube Music: {e}");
            Vec::new()
        },
    };
    if let Some(found) = recognised(song, &music, MatchVia::Lavalink) {
        return Ok(found);
    }
    let videos = hits(node, VIDEOS, &text).await?;
    recognised(song, &videos, MatchVia::Lavalink)
        .or_else(|| guessed(song, &music, MatchVia::Lavalink))
        .or_else(|| guessed(song, &videos, MatchVia::Lavalink))
        .ok_or_else(|| "none of its hits is the song".to_owned())
}

/// The video for some words a person typed: YouTube's first hit.
///
/// # Errors
/// Why the node has none, in words for the log.
pub async fn words(node: &dyn NodeApi, words: &str) -> Result<SongMatch, String> {
    let hits = hits(node, VIDEOS, words).await?;
    first(&hits, MatchVia::Lavalink).ok_or_else(|| "it found nothing".to_owned())
}

/// The YouTube videos `prefix` finds for `text`, in the node's order.
async fn hits(node: &dyn NodeApi, prefix: &str, text: &str) -> Result<Vec<AuxMetadata>, String> {
    let answer = node
        .load(&format!("{prefix}{text}"))
        .await
        .map_err(|e| e.to_string())?;
    match answer {
        LoadResult::Search(tracks) => Ok(tracks.into_iter().filter_map(video).collect()),
        LoadResult::Empty(_) => Ok(Vec::new()),
        LoadResult::Error(e) => Err(e.describe()),
        LoadResult::Track(_) | LoadResult::Playlist(_) => {
            Err("the node answered a search with something else".to_owned())
        },
    }
}

/// `track` as a search hit; `None` for a live stream, or one with no link.
fn video(track: Track) -> Option<AuxMetadata> {
    let info = track.info;
    let url = info.uri.filter(|uri| uri.starts_with("https://"))?;
    if info.is_stream {
        return None;
    }
    Some(AuxMetadata {
        title: Some(info.title),
        artist: Some(info.author.clone()),
        channel: Some(info.author),
        duration: Some(Duration::from_millis(info.length)),
        thumbnail: info.artwork_url,
        source_url: Some(url),
        ..AuxMetadata::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::lavalink::{
        model::{Empty, Exception, PlayerInfo, PlayerUpdate, Severity, TrackInfo, UserData},
        node::{NodeError, NodeEvent, Subscription},
    };
    use crack_metrics::MatchGrade;
    use serenity::{all::GuildId, async_trait};
    use std::sync::Mutex;
    use tokio::sync::mpsc::UnboundedReceiver;

    /// A node that answers each search in turn, and remembers what it was
    /// asked.
    struct Searcher {
        answers: Mutex<Vec<Result<LoadResult, NodeError>>>,
        asked: Mutex<Vec<String>>,
    }

    impl Searcher {
        fn new(mut answers: Vec<Result<LoadResult, NodeError>>) -> Self {
            answers.reverse();
            Self {
                answers: Mutex::new(answers),
                asked: Mutex::default(),
            }
        }
        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl NodeApi for Searcher {
        fn ready(&self) -> bool {
            true
        }
        async fn load(&self, identifier: &str) -> Result<LoadResult, NodeError> {
            self.asked.lock().unwrap().push(identifier.to_owned());
            self.answers.lock().unwrap().pop().expect("one search more")
        }
        async fn update(&self, _: GuildId, _: &PlayerUpdate) -> Result<(), NodeError> {
            unreachable!("a search only loads")
        }
        async fn player(&self, _: GuildId) -> Result<PlayerInfo, NodeError> {
            unreachable!("a search only loads")
        }
        async fn destroy(&self, _: GuildId) -> Result<(), NodeError> {
            unreachable!("a search only loads")
        }
        fn subscribe(&self, _: GuildId) -> (Subscription, UnboundedReceiver<NodeEvent>) {
            unreachable!("a search only loads")
        }
        fn unsubscribe(&self, _: GuildId, _: Subscription) {}
    }

    fn track(title: &str, secs: u64) -> Track {
        Track {
            encoded: "enc".into(),
            info: TrackInfo {
                identifier: "XFkzRNyygfk".into(),
                is_seekable: true,
                author: "Radiohead".into(),
                length: secs * 1000,
                is_stream: false,
                title: title.into(),
                uri: Some(format!("https://www.youtube.com/watch?v={title}")),
                artwork_url: None,
                source_name: "youtube".into(),
            },
            user_data: UserData::default(),
        }
    }

    fn found(tracks: Vec<Track>) -> Result<LoadResult, NodeError> {
        Ok(LoadResult::Search(tracks))
    }

    fn nothing() -> Result<LoadResult, NodeError> {
        Ok(LoadResult::Empty(Empty {}))
    }

    fn creep() -> Hint {
        Hint {
            title: "Creep".into(),
            artists: vec!["Radiohead".into()],
            duration: Some(Duration::from_secs(238)),
            ..Hint::default()
        }
    }

    #[tokio::test]
    async fn a_song_is_looked_for_on_youtube_music_first() {
        let node = Searcher::new(vec![found(vec![
            track("Creep (Live)", 238),
            track("Creep", 238),
        ])]);
        let creep = song(&node, &creep()).await.expect("found");
        assert_eq!(creep.metadata.title.as_deref(), Some("Creep"));
        assert_eq!(creep.metadata.artist.as_deref(), Some("Radiohead"));
        assert_eq!(creep.metadata.duration, Some(Duration::from_secs(238)));
        assert_eq!(creep.url, "https://www.youtube.com/watch?v=Creep");
        assert_eq!(creep.how.via, MatchVia::Lavalink);
        assert_eq!(creep.how.grade, MatchGrade::Strong);
        assert_eq!(node.asked(), ["ytmsearch:Creep Radiohead"]);
    }

    #[tokio::test]
    async fn youtube_is_searched_when_youtube_music_will_not_do() {
        for music in [
            nothing(),
            found(vec![track("Creep", 600)]),
            Err(NodeError::NotReady),
            Ok(LoadResult::Error(Exception {
                message: Some("no".into()),
                severity: Severity::Common,
                cause: None,
            })),
        ] {
            let node = Searcher::new(vec![music, found(vec![track("Creep", 238)])]);
            let creep = song(&node, &creep()).await.expect("found");
            assert_eq!(creep.how.grade, MatchGrade::Strong);
            assert_eq!(
                node.asked(),
                ["ytmsearch:Creep Radiohead", "ytsearch:Creep Radiohead"]
            );
        }
    }

    #[tokio::test]
    async fn a_song_the_node_does_not_have_is_an_error() {
        let node = Searcher::new(vec![nothing(), found(vec![track("Creep", 600)])]);
        assert!(song(&node, &creep()).await.is_err());
        let node = Searcher::new(vec![nothing(), Err(NodeError::NotReady)]);
        assert!(song(&node, &creep()).await.is_err());
    }

    #[tokio::test]
    async fn typed_words_get_youtubes_first_video() {
        let mut stream = track("24/7 radio", 0);
        stream.info.is_stream = true;
        let mut unlinked = track("nowhere", 100);
        unlinked.info.uri = None;
        let hits = vec![stream, unlinked, track("Creep (Live)", 300), track("x", 1)];
        let node = Searcher::new(vec![found(hits)]);
        let live = words(&node, "creep live").await.expect("found");
        assert_eq!(live.metadata.title.as_deref(), Some("Creep (Live)"));
        assert_eq!(live.how.grade, MatchGrade::Words);
        assert_eq!(node.asked(), ["ytsearch:creep live"]);
        let node = Searcher::new(vec![nothing()]);
        assert!(words(&node, "zzz").await.is_err());
    }
}
