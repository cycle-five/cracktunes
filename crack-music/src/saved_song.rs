//! [`SavedSong`]: a song as it is kept, and how it is queued again.

use crate::http_utils;
use crack_types::{ytdl_for_url, Hint, QueryType};
use serde::{Deserialize, Serialize};
use songbird::input::AuxMetadata;
use std::time::Duration;
use url::Url;

const SPOTIFY_TRACK: &str = "https://open.spotify.com/track/";
/// Hosts of uploaded files, whose links expire.
const EXPIRING_HOSTS: [&str; 2] = ["cdn.discordapp.com", "media.discordapp.net"];

/// One song as it is kept: in a saved list, or a parked queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSong {
    pub(crate) link: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) track: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) cover: Option<String>,
    pub(crate) duration: Option<Duration>,
}

impl SavedSong {
    #[must_use]
    pub fn from_hint(song: &Hint) -> Self {
        let meta = song.metadata();
        Self {
            link: song
                .spotify_id
                .as_ref()
                .map(|id| format!("{SPOTIFY_TRACK}{id}")),
            title: meta.title,
            track: meta.track,
            artist: meta.artist,
            album: meta.album,
            cover: meta.thumbnail,
            duration: meta.duration,
        }
    }

    /// What a loading place was asked for, to be looked up again. `None`: an
    /// uploaded file, a list, or nothing.
    #[must_use]
    pub fn of_asked(query: &QueryType) -> Option<Self> {
        match query {
            QueryType::Song(song) => Some(Self::from_hint(song)),
            QueryType::VideoLink(link) => Some(Self {
                link: Some(link.clone()),
                ..Self::default()
            }),
            QueryType::Keywords(words) => Some(Self {
                title: Some(words.clone()),
                ..Self::default()
            }),
            QueryType::NewYoutubeDl((_, meta)) => Self::from_playing(meta),
            QueryType::File(_)
            | QueryType::PlaylistLink(_)
            | QueryType::Songs(_)
            | QueryType::None => None,
        }
    }

    /// `None`: it has no link that lasts.
    #[must_use]
    pub fn from_playing(meta: &AuxMetadata) -> Option<Self> {
        let link = meta.source_url.as_deref()?;
        let url = Url::parse(link).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_some_and(|h| EXPIRING_HOSTS.contains(&h))
        {
            return None;
        }
        Some(Self {
            link: Some(link.to_owned()),
            title: meta.title.clone(),
            track: meta.track.clone(),
            artist: meta.artist.clone(),
            album: meta.album.clone(),
            cover: meta.thumbnail.clone(),
            duration: meta.duration,
        })
    }

    /// A link with a title is queued as it is, with nothing to look up.
    /// `None`: the row holds neither a link nor a title.
    #[must_use]
    pub fn query(&self) -> Option<QueryType> {
        let link = present(&self.link);
        let spotify_id = link
            .and_then(|l| l.strip_prefix(SPOTIFY_TRACK))
            .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()));
        match (link, spotify_id) {
            (Some(link), None) => Some(self.link_query(link)),
            _ => self.hint(spotify_id).map(QueryType::Song),
        }
    }

    #[must_use]
    pub fn metadata(&self) -> AuxMetadata {
        AuxMetadata {
            source_url: self.link.clone(),
            title: self.title.clone(),
            track: self.track.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            thumbnail: self.cover.clone(),
            duration: self.duration,
            ..AuxMetadata::default()
        }
    }

    fn link_query(&self, link: &str) -> QueryType {
        let source = present(&self.title)
            .and_then(|_| ytdl_for_url(http_utils::get_client_old().clone(), link).ok());
        match source {
            Some(ytdl) => QueryType::NewYoutubeDl((ytdl, self.metadata())),
            None => QueryType::VideoLink(link.to_owned()),
        }
    }

    fn hint(&self, spotify_id: Option<&str>) -> Option<Hint> {
        let title = present(&self.track).or_else(|| present(&self.title))?;
        Some(Hint {
            title: title.to_owned(),
            artists: self.artists(),
            album: self.album.clone(),
            duration: self.duration,
            cover: self.cover.clone(),
            spotify_id: spotify_id.map(str::to_owned),
        })
    }

    /// The main artist first. It is read off the `Artist - Track` title, as an
    /// artist's own name may hold a comma. The others stay one entry.
    fn artists(&self) -> Vec<String> {
        let Some(all) = present(&self.artist) else {
            return Vec::new();
        };
        let split = present(&self.track).and_then(|track| {
            let main = self.title.as_deref()?.strip_suffix(track)?;
            let main = main.strip_suffix(" - ")?;
            let rest = all.strip_prefix(main)?;
            if rest.is_empty() {
                Some(vec![main.to_owned()])
            } else {
                let others = rest.strip_prefix(", ")?;
                Some(vec![main.to_owned(), others.to_owned()])
            }
        });
        split.unwrap_or_else(|| vec![all.to_owned()])
    }
}

pub(crate) fn present(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::SavedSong;
    use crack_types::{Hint, QueryType};
    use serenity::all::Attachment;
    use songbird::input::AuxMetadata;
    use std::time::Duration;

    const LINK: &str = "https://www.youtube.com/watch?v=XFkzRNyygfk";

    fn hint() -> Hint {
        Hint {
            title: "Creep".into(),
            artists: vec!["Radiohead".into()],
            album: Some("Pablo Honey".into()),
            duration: Some(Duration::from_millis(238_640)),
            cover: Some("https://i.example/cover.jpg".into()),
            spotify_id: Some("70LcF31zb1H0PyJoS1Sx1r".into()),
        }
    }

    fn meta(link: &str) -> AuxMetadata {
        AuxMetadata {
            source_url: Some(link.to_owned()),
            title: Some("Radiohead - Creep".into()),
            duration: Some(Duration::from_secs(238)),
            ..AuxMetadata::default()
        }
    }

    #[test]
    fn a_saved_song_survives_json() {
        for song in [
            SavedSong::from_hint(&hint()),
            SavedSong::from_playing(&meta(LINK)).unwrap(),
        ] {
            let json = serde_json::to_string(&song).unwrap();
            let back: SavedSong = serde_json::from_str(&json).unwrap();
            assert_eq!(back, song, "{json}");
        }
    }

    #[test]
    fn what_was_asked_becomes_a_song() {
        let again = |query: &QueryType| SavedSong::of_asked(query).and_then(|s| s.query());

        match again(&QueryType::Song(hint())) {
            Some(QueryType::Song(back)) => assert_eq!(back.match_keys(), hint().match_keys()),
            other => panic!("not a song: {other:?}"),
        }
        match again(&QueryType::VideoLink(LINK.to_owned())) {
            Some(QueryType::VideoLink(link)) => assert_eq!(link, LINK),
            other => panic!("not a link: {other:?}"),
        }
        match again(&QueryType::Keywords("creep radiohead".into())) {
            Some(QueryType::Song(back)) => assert_eq!(back.search_text(), "creep radiohead"),
            other => panic!("not searched for: {other:?}"),
        }
        let source = crack_types::ytdl_for_url(reqwest::Client::new(), LINK).unwrap();
        match again(&QueryType::NewYoutubeDl((source, meta(LINK)))) {
            Some(QueryType::NewYoutubeDl((_, back))) => assert_eq!(back, meta(LINK)),
            other => panic!("not a read link: {other:?}"),
        }

        // A read link whose link expires has no lasting form.
        let source = crack_types::ytdl_for_url(reqwest::Client::new(), LINK).unwrap();
        let upload = meta("https://cdn.discordapp.com/attachments/1/2/a.mp3");
        assert_eq!(
            SavedSong::of_asked(&QueryType::NewYoutubeDl((source, upload))),
            None
        );
        let file: Attachment = serde_json::from_str(
            r#"{"id":"1","filename":"a.mp3","size":1,"url":"https://cdn.discordapp.com/a.mp3",
                "proxy_url":"https://media.discordapp.net/a.mp3"}"#,
        )
        .unwrap();
        for query in [
            QueryType::File(file),
            QueryType::PlaylistLink("https://www.youtube.com/playlist?list=PL1".into()),
            QueryType::Songs(vec![hint()]),
            QueryType::None,
        ] {
            assert_eq!(SavedSong::of_asked(&query), None, "{query:?}");
        }
    }
}
