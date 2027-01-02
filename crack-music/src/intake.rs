//! What `/play` is given: [`classify`] says what kind of thing it is, and
//! [`resolve`] turns that into something the queueing path can run.
//!
//! `classify` is pure and total, so every input has an answer that needs no
//! network. All lookups live in `resolve`.

use crate::http_utils;
use crate::music::query::{lyra_query, spotify_query, NewQueryType, ResolvedQuery};
use crate::sources::lyra::{self, parse_lyra_url, LyraLink};
use crate::sources::sleevenote;
use colored::Colorize as _;
use crack_common::errors::{CrackedError, Error};
use crack_common::messages::{
    LYRA_GP_ONE_SONG, LYRA_UNSUPPORTED_KIND, SOUNDCLOUD_PROTECTED, SPOTIFY_GP_ONE_SONG,
    SPOTIFY_NOTHING_PLAYABLE, SUNO_UNSUPPORTED,
};
use crack_common::CrackedResult;
use crack_metrics::{ExpandSource, ResolveOutcome};
use crack_types::{
    canonical_youtube_playlist_url, is_public_http_url, is_soundcloud, ytdl_details, ytdl_for_url,
    AuxMetadata, Hint, QueryType,
};
use songbird::input::Compose as _;
use url::Url;

/// Hosts whose links are resolved through Spotify's listing, never fetched.
const SPOTIFY_HOSTS: [&str; 3] = ["open.spotify.com", "play.spotify.com", "spotify.link"];

/// What the user asked for. Built by [`classify`], consumed by [`resolve`].
#[derive(Clone, Debug)]
pub enum Request {
    /// Not a link: search words.
    Search(String),
    /// A link whose host is exactly `www.youtube.com`, or a playlist link on
    /// any YouTube host. `raw` is the input, untouched.
    Youtube { raw: String, link: YoutubeLink },
    /// A Spotify URL (`open.spotify.com`, `play.spotify.com`, `spotify.link`) or a `spotify:` URI, unparsed.
    Spotify(String),
    /// A link whose host is exactly [`lyra::LYRA_HOST`], unparsed.
    Lyra(String),
    /// A file uploaded with the command.
    Attachment(Box<serenity::all::Attachment>),
    /// Any other link that has a host.
    OtherUrl(String),
    /// A Suno link. yt-dlp refuses the site on purpose, so it is never asked.
    Suno,
}

impl Request {
    /// Whether resolving this takes an HTTP round trip slow enough that a
    /// command should defer its reply first.
    #[must_use]
    pub fn needs_lookup(&self) -> bool {
        matches!(self, Request::Spotify(_) | Request::Lyra(_))
    }
}

/// The shapes a `www.youtube.com` link can take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum YoutubeLink {
    /// A `list=` / `playlist=` id that validated; `canonical` is the rebuilt playlist URL.
    Playlist { canonical: String },
    /// A `list=` / `playlist=` that did not validate, and no `v=`.
    BadPlaylist,
    /// Everything else on the host.
    Video,
}

/// Bounds on what a lookup may bring back.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Most entries a listing that pages itself may return.
    pub playlist: u64,
}

/// Decide what `input` is. `attachment` is the file uploaded with the command, if any.
pub fn classify(input: &str, attachment: Option<serenity::all::Attachment>) -> Request {
    let url_data = match Url::parse(input) {
        Ok(url_data) => url_data,
        Err(e) => {
            // 🪤 This is the ORDINARY path, not a failure. `Url::parse` returns
            // `RelativeUrlWithoutBase` for anything that is not a URL -- which
            // is to say, for every `/play bohemian rhapsody`. Search keywords
            // are what most people give this command, and they are handled
            // correctly; logging ERROR first said the opposite.
            //
            // Observed in production filling the log alongside #511 and #512.
            // Kept at `debug!` rather than deleted because a *different* parse
            // failure here would still be worth seeing.
            tracing::debug!("not a URL, treating as search keywords: {}", e);
            return Request::Search(input.to_string());
        },
    };
    match url_data.host_str() {
        None => {
            // `spotify:album:<id>` is as valid as `spotify:track:<id>`, so the
            // kind is read from the URI rather than assumed to be a track.
            if input.starts_with("spotify:") {
                Request::Spotify(input.to_string())
            } else {
                Request::Search(input.to_string())
            }
        },
        Some(host) if SPOTIFY_HOSTS.contains(&host) => Request::Spotify(input.to_string()),
        Some("cdn.discordapp.com") if let Some(file) = attachment => {
            tracing::info!(
                "{}: {}",
                "attachement file".blue(),
                input.underline().blue()
            );
            Request::Attachment(Box::new(file))
        },
        Some(lyra::LYRA_HOST) => Request::Lyra(input.to_string()),
        Some("suno.com" | "www.suno.com") => Request::Suno,
        Some("www.youtube.com") => {
            let has_list = url_data
                .query_pairs()
                .any(|(key, _)| key == "list" || key == "playlist");
            let has_video = url_data.query_pairs().any(|(key, _)| key == "v");
            // 🔒 A playlist link is carried on as a URL rebuilt from its
            // validated id, never as the raw `list=` value. That value used
            // to be passed along as-is and reach yt-dlp as its first
            // positional argument, where `list=--batch-file%3D…` made it an
            // option. See `canonical_youtube_playlist_url`.
            let link = match canonical_youtube_playlist_url(input) {
                Some(canonical) => YoutubeLink::Playlist { canonical },
                // Nothing but a bad `list=` to go on.
                None if has_list && !has_video => YoutubeLink::BadPlaylist,
                // A video link, perhaps with a `list=` we don't accept.
                // The whole URL goes on, and it starts with `https://`, so
                // yt-dlp cannot take it for an option.
                None => YoutubeLink::Video,
            };
            Request::Youtube {
                raw: input.to_string(),
                link,
            }
        },
        // A playlist link on another YouTube host (`music.`, `m.`, bare):
        // the same rebuilt URL as above. Handed to yt-dlp as one track, a
        // list with a single removed video failed as a whole.
        Some(_) if let Some(canonical) = canonical_youtube_playlist_url(input) => {
            Request::Youtube {
                raw: input.to_string(),
                link: YoutubeLink::Playlist { canonical },
            }
        },
        // For all other domains fall back to yt-dlp.
        Some(_) => Request::OtherUrl(input.to_string()),
    }
}

/// Turn a [`Request`] into a query the queueing path can run.
///
/// # Errors
/// A refused link, a failed Spotify lookup, or yt-dlp unable to read a link.
pub async fn resolve(request: Request, limits: Limits) -> Result<ResolvedQuery, Error> {
    let plain = |query: QueryType| ResolvedQuery {
        query: NewQueryType(query),
        shortfall: None,
        cap: None,
        stands_in: false,
    };
    match request {
        Request::Search(words) => Ok(plain(QueryType::Keywords(words))),
        Request::Youtube { raw, link } => match link {
            YoutubeLink::Playlist { canonical } => {
                tracing::warn!(
                    "{}: {}",
                    "youtube playlist".blue(),
                    canonical.underline().blue()
                );
                Ok(plain(QueryType::PlaylistLink(canonical)))
            },
            YoutubeLink::BadPlaylist => Err(CrackedError::InvalidPlaylist.into()),
            YoutubeLink::Video => {
                tracing::warn!("{}: {}", "youtube video".blue(), raw.underline().blue());
                Ok(plain(QueryType::VideoLink(raw)))
            },
        },
        Request::Spotify(raw) => {
            // Spotify is resolved to *searches*, never to audio: sleevenote
            // gives us titles and artists, and the tracks themselves are
            // found on YouTube.
            let found =
                timed_expand(ExpandSource::Spotify, spotify_query(&raw, limits.playlist)).await?;
            Ok(ResolvedQuery {
                query: NewQueryType(found.query),
                shortfall: found.shortfall,
                cap: found.cap,
                stands_in: false,
            })
        },
        Request::Lyra(raw) => {
            // Resolved to searches, like Spotify; Lyra is never fetched as audio.
            let found = timed_expand(ExpandSource::Lyra, lyra_query(&raw, limits.playlist)).await?;
            Ok(ResolvedQuery {
                query: NewQueryType(found.query),
                shortfall: found.shortfall,
                cap: found.cap,
                stands_in: false,
            })
        },
        Request::Attachment(file) => Ok(plain(QueryType::File(*file))),
        Request::Suno => Err(CrackedError::Other(SUNO_UNSUPPORTED).into()),
        Request::OtherUrl(raw) => {
            // 🔒 yt-dlp's generic extractor fetches whatever it is handed,
            // so a link to 127.0.0.1, the LAN or a metadata endpoint is
            // refused before it gets there.
            let parsed = Url::parse(&raw).map_err(|_| CrackedError::UrlNotAllowed)?;
            if !is_public_http_url(&parsed).await {
                tracing::warn!("refusing non-public link: {}", raw);
                return Err(CrackedError::UrlNotAllowed.into());
            }
            tracing::warn!("intake: domain: {:?}, using yt-dlp", parsed.host_str());
            tracing::warn!("intake: {}: {}", "LINK".blue(), raw.underline().blue());
            let mut ytdl = ytdl_for_url(http_utils::get_client_old().clone(), &raw)?;
            // This can fail whenever yt-dlp cannot parse a track from the URL.
            let metadata = match timed_expand(ExpandSource::OtherUrl, ytdl.aux_metadata()).await {
                Ok(metadata) => metadata,
                Err(e) => {
                    tracing::error!("yt-dlp error: {}", e);
                    if is_soundcloud(&parsed) && is_protected(&e.to_string()) {
                        let song = timed_expand(ExpandSource::OtherUrl, ytdl_details(&raw)).await;
                        let song = song.ok().and_then(song_of);
                        let song = song.ok_or(CrackedError::Other(SOUNDCLOUD_PROTECTED))?;
                        return Ok(ResolvedQuery {
                            stands_in: true,
                            ..plain(QueryType::Song(song))
                        });
                    }
                    return Err(CrackedError::AudioStream(e).into());
                },
            };
            Ok(plain(QueryType::NewYoutubeDl((ytdl, metadata))))
        },
    }
}

/// Whether yt-dlp refused a song because it has DRM.
fn is_protected(error: &str) -> bool {
    error.contains("DRM protected")
}

/// The song `known` describes, to search for. `None` without a title.
fn song_of(known: AuxMetadata) -> Option<Hint> {
    Some(Hint {
        title: known.title.filter(|title| !title.trim().is_empty())?,
        artists: known.artist.into_iter().collect(),
        duration: known.duration,
        cover: known.thumbnail,
        ..Hint::default()
    })
}

/// Run one expand step and record how long it took and how it ended, under
/// `source`: see `cracktunes_expand_duration_seconds` in docs/metrics.md.
pub async fn timed_expand<T, E>(
    source: ExpandSource,
    step: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let began = std::time::Instant::now();
    let result = step.await;
    let outcome = if result.is_ok() {
        ResolveOutcome::Ok
    } else {
        ResolveOutcome::Error
    };
    crack_metrics::link_expanded(source, outcome, began.elapsed());
    result
}

/// Resolve a request that must be exactly one song (the game's rule).
///
/// Words are passed on untouched. An http(s) link is a `VideoLink`, and the
/// queueing path decides what it can play; anything else is searched for as
/// words. A Lyra link must be a single track, and is read into a search.
///
/// # Errors
/// A Spotify or Lyra lookup that fails, or a Spotify or Lyra link that is not a single song.
pub async fn resolve_one(request: Request) -> CrackedResult<QueryType> {
    match request {
        Request::Search(words) => Ok(QueryType::Keywords(words)),
        Request::Youtube { raw, .. } | Request::OtherUrl(raw) => {
            // `/gp submit`'s old rule: only an exact-case http(s) link is a
            // link; anything else is searched for as words.
            if raw.starts_with("https://") || raw.starts_with("http://") {
                Ok(QueryType::VideoLink(raw))
            } else {
                Ok(QueryType::Keywords(raw))
            }
        },
        Request::Spotify(url) => {
            // An album or playlist is refused rather than quietly reduced to
            // its first track: *which* song a player submits is the whole
            // game, so choosing one for them would replace their move with
            // ours and they would never know.
            let resolution = sleevenote::resolve_spotify(&url).await?;
            if resolution.media_type.is_collection() {
                return Err(CrackedError::Other(SPOTIFY_GP_ONE_SONG));
            }
            let song = resolution
                .hints()
                .into_iter()
                .next()
                .ok_or(CrackedError::Other(SPOTIFY_NOTHING_PLAYABLE))?;
            Ok(QueryType::Song(song))
        },
        Request::Lyra(raw) => {
            // Same rule as Spotify, and decided from the link alone, before
            // any request is made.
            match parse_lyra_url(&raw) {
                Some(LyraLink::Track { .. }) => lyra_query(&raw, 1).await.map(|found| found.query),
                Some(LyraLink::Listing { .. }) => Err(CrackedError::Other(LYRA_GP_ONE_SONG)),
                None => Err(CrackedError::Other(LYRA_UNSUPPORTED_KIND)),
            }
        },
        Request::Attachment(file) => Ok(QueryType::File(*file)),
        Request::Suno => Err(CrackedError::Other(SUNO_UNSUPPORTED)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crack_common::messages::{LYRA_GP_ONE_SONG, LYRA_UNSUPPORTED_KIND};
    use serenity::all::Attachment;

    fn attachment(url: &str) -> Attachment {
        let json = format!(
            r#"{{"id":"1","filename":"a.mp3","size":1,"url":"{url}","proxy_url":"{url}"}}"#
        );
        serde_json::from_str::<Attachment>(&json).expect("attachment literal")
    }

    fn kind(input: &str) -> &'static str {
        match classify(input, None) {
            Request::Search(_) => "search",
            Request::Youtube {
                link: YoutubeLink::Video,
                ..
            } => "yt-video",
            Request::Youtube {
                link: YoutubeLink::Playlist { .. },
                ..
            } => "yt-playlist",
            Request::Youtube {
                link: YoutubeLink::BadPlaylist,
                ..
            } => "yt-bad-playlist",
            Request::Spotify(_) => "spotify",
            Request::Attachment(_) => "attachment",
            Request::OtherUrl(_) => "other-url",
            Request::Lyra(_) => "lyra",
            Request::Suno => "suno",
        }
    }

    #[test]
    fn every_input_is_classified_as_play_always_did() {
        for (input, expected) in [
            ("bohemian rhapsody", "search"),
            ("spotify greatest hits", "search"),
            ("", "search"),
            ("artist: song", "search"),
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "yt-video"),
            ("HTTPS://WWW.YOUTUBE.COM/watch?v=dQw4w9WgXcQ", "yt-video"),
            (
                "https://www.youtube.com/watch?v=abc&title=spotify-rip",
                "yt-video",
            ),
            (
                "https://www.youtube.com/playlist?list=PL0123456789",
                "yt-playlist",
            ),
            (
                "https://www.youtube.com/watch?v=abc&list=PL0123456789",
                "yt-playlist",
            ),
            (
                "https://www.youtube.com/watch?v=abc&list=--batch-file%3D%2Fproc%2Fself%2Fenviron",
                "yt-video",
            ),
            (
                "https://www.youtube.com/playlist?list=--batch-file%3D%2Fproc%2Fself%2Fenviron",
                "yt-bad-playlist",
            ),
            (
                "https://www.youtube.com/playlist?playlist=-x",
                "yt-bad-playlist",
            ),
            // Only `www.youtube.com` videos are special-cased; the rest go to yt-dlp.
            ("https://youtu.be/dQw4w9WgXcQ", "other-url"),
            ("https://youtube.com/watch?v=dQw4w9WgXcQ", "other-url"),
            ("https://m.youtube.com/watch?v=dQw4w9WgXcQ", "other-url"),
            ("https://music.youtube.com/watch?v=dQw4w9WgXcQ", "other-url"),
            // A playlist on any YouTube host is a playlist: handed to yt-dlp
            // as one track, a list with a removed video failed as a whole.
            (
                "https://music.youtube.com/playlist?list=PL0123456789",
                "yt-playlist",
            ),
            (
                "https://music.youtube.com/watch?v=abc&list=PL0123456789",
                "yt-playlist",
            ),
            (
                "https://youtube.com/playlist?list=PL0123456789",
                "yt-playlist",
            ),
            (
                "https://m.youtube.com/playlist?list=PL0123456789",
                "yt-playlist",
            ),
            // A bad id is not rebuilt; the link goes on as any other link.
            (
                "https://music.youtube.com/playlist?list=--batch-file",
                "other-url",
            ),
            (
                "https://open.spotify.com/track/3Vr5jdQHibI2q0A0KW4RWk",
                "spotify",
            ),
            (
                "https://open.spotify.com/album/1XkGORuUX2QGOEIL4EbJKm?si=abc",
                "spotify",
            ),
            (
                "https://open.spotify.com/intl-de/playlist/37i9dQZF1DXcBWIGoYBM5M",
                "spotify",
            ),
            (
                "https://play.spotify.com/track/3Vr5jdQHibI2q0A0KW4RWk",
                "spotify",
            ),
            ("https://spotify.link/abc123", "spotify"),
            ("spotify:track:3Vr5jdQHibI2q0A0KW4RWk", "spotify"),
            ("https://not-spotify.com/track/123", "other-url"),
            (
                "https://open.spotify.com.evil.example/track/123",
                "other-url",
            ),
            ("https://soundcloud.com/artist/song", "other-url"),
            ("http://127.0.0.1:8080/x", "other-url"),
            // Used to be `file.unwrap()` on `None`.
            (
                "https://cdn.discordapp.com/attachments/1/2/a.mp3",
                "other-url",
            ),
        ] {
            assert_eq!(kind(input), expected, "{input:?}");
        }
    }

    #[test]
    fn the_raw_link_and_the_canonical_playlist_are_both_kept() {
        let raw = "https://www.youtube.com/watch?v=abc&list=PL0123456789";
        let Request::Youtube { raw: kept, link } = classify(raw, None) else {
            panic!("youtube")
        };
        assert_eq!(kept, raw);
        assert_eq!(
            link,
            YoutubeLink::Playlist {
                canonical: "https://www.youtube.com/playlist?list=PL0123456789".into()
            }
        );
    }

    #[test]
    fn a_discord_file_link_with_its_file_is_an_attachment() {
        let file = attachment("https://cdn.discordapp.com/attachments/1/2/a.mp3");
        assert!(matches!(
            classify(
                "https://cdn.discordapp.com/attachments/1/2/a.mp3",
                Some(file.clone())
            ),
            Request::Attachment(_)
        ));
        // The file only counts for its own host.
        assert!(matches!(
            classify("bohemian rhapsody", Some(file)),
            Request::Search(_)
        ));
    }

    const LIMITS: Limits = Limits { playlist: 300 };

    #[tokio::test]
    async fn what_needs_no_lookup_resolves_without_one() {
        let query = |r: ResolvedQuery| {
            assert!(r.shortfall.is_none());
            r.query.0
        };
        assert!(matches!(
            query(resolve(classify("bohemian rhapsody", None), LIMITS).await.unwrap()),
            QueryType::Keywords(k) if k == "bohemian rhapsody"
        ));
        let video = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        assert!(matches!(
            query(resolve(classify(video, None), LIMITS).await.unwrap()),
            QueryType::VideoLink(u) if u == video
        ));
        assert!(matches!(
            query(resolve(classify("https://www.youtube.com/watch?v=abc&list=PL0123456789", None), LIMITS).await.unwrap()),
            QueryType::PlaylistLink(u) if u == "https://www.youtube.com/playlist?list=PL0123456789"
        ));
    }

    #[tokio::test]
    async fn a_bad_playlist_and_a_private_address_are_refused_before_anything_runs() {
        let bad = resolve(
            classify("https://www.youtube.com/playlist?list=--batch-file", None),
            LIMITS,
        )
        .await;
        assert_eq!(
            bad.unwrap_err().to_string(),
            CrackedError::InvalidPlaylist.to_string()
        );
        for url in [
            "http://127.0.0.1:8080/x",
            "http://192.168.1.1/a.mp3",
            "http://169.254.169.254/latest/meta-data/",
            "https://cdn.discordapp.com.evil.example@10.0.0.1/a.mp3",
        ] {
            let refused = resolve(classify(url, None), LIMITS).await;
            assert_eq!(
                refused.unwrap_err().to_string(),
                CrackedError::UrlNotAllowed.to_string(),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn one_song_from_words_or_a_link_is_passed_on_untouched() {
        assert!(matches!(
            resolve_one(classify("bohemian rhapsody", None)).await,
            Ok(QueryType::Keywords(k)) if k == "bohemian rhapsody"
        ));
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=abc&list=PL0123456789",
            "https://www.youtube.com/playlist?list=--batch-file",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://soundcloud.com/artist/song",
        ] {
            assert!(
                matches!(resolve_one(classify(url, None)).await, Ok(QueryType::VideoLink(u)) if u == url),
                "{url}"
            );
        }
    }

    #[test]
    fn only_a_lookup_asks_the_command_to_defer() {
        assert!(classify(
            "https://open.spotify.com/track/3Vr5jdQHibI2q0A0KW4RWk",
            None
        )
        .needs_lookup());
        assert!(classify("spotify:album:1XkGORuUX2QGOEIL4EbJKm", None).needs_lookup());
        for input in [
            "bohemian rhapsody",
            "https://www.youtube.com/watch?v=x",
            "https://soundcloud.com/a/b",
        ] {
            assert!(!classify(input, None).needs_lookup(), "{input}");
        }
    }

    #[tokio::test]
    async fn one_song_from_a_link_that_is_not_http_is_searched_as_words() {
        for input in [
            "ftp://example.com/a.mp3",
            "rtsp://example.com/stream",
            "foo://bar",
            "HTTPS://www.youtube.com/watch?v=dQw4w9WgXcQ",
            // Starts like a link but is not a parseable URL: a search, where
            // the old classifier made it a link that could only fail.
            "https://foo bar",
        ] {
            assert!(
                matches!(resolve_one(classify(input, None)).await, Ok(QueryType::Keywords(k)) if k == input),
                "{input}"
            );
        }
    }

    #[tokio::test]
    async fn one_song_from_an_attachment_is_its_file() {
        let url = "https://cdn.discordapp.com/attachments/1/2/a.mp3";
        let request = classify(url, Some(attachment(url)));
        assert!(matches!(resolve_one(request).await, Ok(QueryType::File(_))));
    }

    #[test]
    fn a_protected_song_is_searched_for_by_what_is_known_of_it() {
        let known = AuxMetadata {
            title: Some("Raw Thoughts VII".into()),
            artist: Some("Chris Webby".into()),
            duration: Some(std::time::Duration::from_secs(420)),
            source_url: Some("https://soundcloud.com/a/b".into()),
            ..AuxMetadata::default()
        };
        let song = song_of(known.clone()).unwrap();
        assert_eq!(song.search_text(), "Raw Thoughts VII Chris Webby");
        // The length is what tells an edit or another part from the song.
        assert_eq!(song.duration, known.duration);
        let title = Some(" ".into());
        assert_eq!(song_of(AuxMetadata { title, ..known }), None);
    }

    #[test]
    fn only_drm_makes_a_song_protected() {
        let said = "yt-dlp failed with non-zero status code: ERROR: [soundcloud] 1: This video is DRM protected";
        assert!(is_protected(said));
        assert!(!is_protected(
            "ERROR: [soundcloud] drm-song: Unable to download JSON"
        ));
    }

    /// The whole way for a song SoundCloud protects: refused, described, and
    /// found on YouTube as the same part of the series, at the same length.
    #[tokio::test]
    #[ignore = "hits live SoundCloud and YouTube and needs yt-dlp on PATH"]
    async fn a_protected_soundcloud_song_is_found_on_youtube() {
        let link = "https://soundcloud.com/chriswebby/raw-thoughts-vii";
        let limits = Limits { playlist: 1 };
        let resolved = resolve(classify(link, None), limits).await.unwrap();
        assert!(resolved.stands_in);
        let NewQueryType(QueryType::Song(song)) = resolved.query else {
            panic!("expected a search for a song");
        };
        let client = crack_testing::CrackTrackClient::default();
        let found = client.find_song(&song).await.unwrap();
        println!(
            "{song:?}\n=> {} {:?} {:?}",
            found.url, found.metadata.title, found.how
        );
        let title = found.metadata.title.unwrap();
        assert!(title.contains("Raw Thoughts VII"), "{title}");
    }

    #[tokio::test]
    async fn a_suno_link_is_answered_and_never_looked_up() {
        for link in [
            "https://suno.com/song/8d670622-4fa0-4c60-81da-71aff72bd459",
            "https://www.suno.com/s/abc",
        ] {
            assert_eq!(kind(link), "suno", "{link}");
            let limits = Limits { playlist: 1 };
            let error = resolve(classify(link, None), limits).await.unwrap_err();
            assert_eq!(error.to_string(), SUNO_UNSUPPORTED);
            let error = resolve_one(classify(link, None)).await.unwrap_err();
            assert_eq!(error.to_string(), SUNO_UNSUPPORTED);
        }
        assert_eq!(kind("https://suno.com.example.net/song/a"), "other-url");
        assert_eq!(kind("suno"), "search");
    }

    #[test]
    fn lyra_links_are_classified_by_their_exact_host() {
        for (input, expected) in [
            ("https://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg", "lyra"),
            ("https://listen.lyramusic.app/playlist/43fXy9w9PuTpNEVwnwNrYB", "lyra"),
            ("https://listen.lyramusic.app/album/b2f89df4d5af5d4bfa66ae566bc1c2da?providerType=deezer&providerId=8497029", "lyra"),
            ("https://LISTEN.LYRAMUSIC.APP/track/6526b1OpKSQUsQSkqRlgUg", "lyra"),
            ("https://listen.lyramusic.app/artist/abc", "lyra"),
            ("https://listen.lyramusic.app.evil.example/track/6526b1OpKSQUsQSkqRlgUg", "other-url"),
            ("https://lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg", "other-url"),
            ("https://www.youtube.com/watch?v=abc&title=listen.lyramusic.app", "yt-video"),
            ("listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg", "search"),
        ] {
            assert_eq!(kind(input), expected, "{input:?}");
        }
    }

    #[tokio::test]
    async fn one_song_refuses_a_lyra_album_or_playlist_without_looking_it_up() {
        for url in [
            "https://listen.lyramusic.app/playlist/43fXy9w9PuTpNEVwnwNrYB",
            "https://listen.lyramusic.app/album/abc?providerType=deezer&providerId=8497029",
        ] {
            let request = classify(url, None);
            assert!(request.needs_lookup(), "{url}");
            assert_eq!(
                resolve_one(request).await.unwrap_err().to_string(),
                LYRA_GP_ONE_SONG,
                "{url}"
            );
        }
        let err = resolve_one(classify("https://listen.lyramusic.app/user/abc", None))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), LYRA_UNSUPPORTED_KIND);
    }

    #[tokio::test]
    async fn a_lyra_link_that_cannot_be_played_is_refused_by_resolve_too() {
        let err = resolve(
            classify("https://listen.lyramusic.app/radio/abc", None),
            LIMITS,
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), LYRA_UNSUPPORTED_KIND);
    }
}
