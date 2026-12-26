//! Lyra Music links.
//!
//! [Lyra Music](https://listen.lyramusic.app) is a web player that shares
//! tracks, albums and playlists as `listen.lyramusic.app` links. A Lyra link
//! carries no audio and no title, only an id, so this module is *resolution
//! only*: a link in, searches for the songs it names out. Lyra is never the
//! audio source; the songs are found by searching, as for Spotify links.
//!
//! What is here:
//!
//! - the pure URL parser and its types ([`parse_lyra_url`], [`LyraLink`]);
//! - a pure reader for Lyra's link-preview page ([`parse_preview`]). Lyra
//!   serves a small HTML page with Open Graph tags (title, artist) only to
//!   link-preview crawlers, which is why [`USER_AGENT`] imitates one;
//! - the small HTTP layer that fetches that page: a dedicated client
//!   ([`client`]: no redirects, 5 s timeout), a size-capped GET ([`get_text`])
//!   and [`fetch_preview`].
//!
//! The user's string is never fetched: every request is built from the
//! validated parts a [`LyraLink`] holds.

use crate::sources::deezer::{self, DeezerFailure};
use crack_common::errors::CrackedError;
use crack_common::format::{clip, escape};
use crack_common::messages::{
    LYRA_LISTING_UNREADABLE, LYRA_LOOKUP_FAILED, LYRA_NOTHING_PLAYABLE, LYRA_UNSUPPORTED_KIND,
};
use crack_types::Hint;
use scraper::{Html, Selector};
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;

/// The only host that makes a link a Lyra link, matched exactly.
pub const LYRA_HOST: &str = "listen.lyramusic.app";

/// The longest path id accepted; anything longer is not a Lyra id.
const MAX_ID_LEN: usize = 64;

/// A Spotify id is always this many characters.
const SPOTIFY_ID_LEN: usize = 22;

/// How long any one request to Lyra may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The most of a preview page we read; the real ones are a few hundred bytes.
const PREVIEW_MAX_BYTES: usize = 256 * 1024;

/// What we send as `User-Agent`. Lyra serves its Open Graph page only to
/// link-preview crawlers, and Discord's is the one it knows.
pub const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; cracktunes/",
    env!("CARGO_PKG_VERSION"),
    "; like Discordbot)"
);

/// Which kind of listing a Lyra link points at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListingKind {
    /// An album.
    Album,
    /// A playlist.
    Playlist,
}

impl ListingKind {
    /// The path segment Lyra and Deezer use for this kind.
    #[must_use]
    pub fn segment(self) -> &'static str {
        match self {
            ListingKind::Album => "album",
            ListingKind::Playlist => "playlist",
        }
    }
}

/// The service a Lyra listing was imported from, as named by the link's
/// `providerType` and `providerId` query parameters.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Origin {
    /// A Deezer id.
    Deezer(u64),
    /// A Spotify id: 22 characters of `[0-9A-Za-z]`.
    Spotify(String),
}

/// A Lyra link that names something we can turn into searches.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LyraLink {
    /// One song.
    Track {
        /// The id in the path.
        code: String,
    },
    /// An album or playlist.
    Listing {
        /// Album or playlist.
        kind: ListingKind,
        /// The id in the path.
        id: String,
        /// Where the listing came from, if the link says so and the claim
        /// validates; a shared playlist has none.
        origin: Option<Origin>,
    },
}

/// Parse a Lyra link.
///
/// Returns `None` unless the host is exactly [`LYRA_HOST`] and the path is
/// `/track/{id}`, `/album/{id}` or `/playlist/{id}` with a valid id. Every
/// other Lyra page (artists, users, radio, jams, auth) names nothing playable.
///
/// The origin is advisory: an unknown or malformed `providerType` /
/// `providerId` is dropped rather than guessed at, leaving `origin: None`.
#[must_use]
pub fn parse_lyra_url(input: &str) -> Option<LyraLink> {
    let url = Url::parse(input).ok()?;
    if url.host_str() != Some(LYRA_HOST) {
        return None;
    }
    let mut segments = url.path_segments()?;
    let (kind, id) = (segments.next()?, segments.next()?);
    // One optional trailing slash is not a segment.
    match segments.next() {
        None | Some("") => {},
        Some(_) => return None,
    }
    if segments.next().is_some() || !valid_id(id) {
        return None;
    }
    let kind = match kind {
        "track" => {
            return Some(LyraLink::Track {
                code: id.to_string(),
            })
        },
        "album" => ListingKind::Album,
        "playlist" => ListingKind::Playlist,
        _ => return None,
    };
    Some(LyraLink::Listing {
        kind,
        id: id.to_string(),
        origin: parse_origin(&url),
    })
}

/// 1-64 ASCII alphanumerics.
fn valid_id(id: &str) -> bool {
    (1..=MAX_ID_LEN).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Read and validate `providerType` / `providerId`. `providerType` is matched
/// case-sensitively: the app only writes it lower-case, and an unknown value
/// must mean "no origin".
fn parse_origin(url: &Url) -> Option<Origin> {
    let mut kind = None;
    let mut id = None;
    // A repeated key is last-wins.
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "providerType" => kind = Some(value.into_owned()),
            "providerId" => id = Some(value.into_owned()),
            _ => {},
        }
    }
    let id = id?;
    match kind?.as_str() {
        "deezer" => {
            let digits = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
            digits
                .then(|| id.parse().ok())
                .flatten()
                .map(Origin::Deezer)
        },
        "spotify" => (id.len() == SPOTIFY_ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then_some(Origin::Spotify(id)),
        _ => None,
    }
}

/// What kind of thing a preview page describes, from its `og:type`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PreviewKind {
    /// `music.song`.
    Song,
    /// `music.playlist`.
    Playlist,
    /// Any other, or no, type.
    Other,
}

/// What Lyra's link-preview page says about a link.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Preview {
    /// `og:title`: the song or listing name.
    pub title: String,
    /// `og:description`: the artist for a song, the size for a playlist.
    pub description: Option<String>,
    /// `og:type`.
    pub kind: PreviewKind,
}

/// The trimmed `content` of the first `<meta property="{property}">`, if it
/// is not blank. `scraper` has already decoded the entities.
fn og_content(doc: &Html, property: &str) -> Option<String> {
    let selector = Selector::parse(&format!(r#"meta[property="{property}"]"#)).ok()?;
    let content = doc
        .select(&selector)
        .next()?
        .value()
        .attr("content")?
        .trim();
    (!content.is_empty()).then(|| content.to_string())
}

/// Read Lyra's link-preview page. `None` when there is no non-empty
/// `og:title`: that is what a browser's app shell, an error page or junk
/// looks like.
#[must_use]
pub fn parse_preview(html: &str) -> Option<Preview> {
    let doc = Html::parse_document(html);
    let title = og_content(&doc, "og:title")?;
    let kind = match og_content(&doc, "og:type").as_deref() {
        Some("music.song") => PreviewKind::Song,
        Some("music.playlist") => PreviewKind::Playlist,
        _ => PreviewKind::Other,
    };
    Some(Preview {
        title,
        description: og_content(&doc, "og:description"),
        kind,
    })
}

/// Why a request to Lyra gave nothing to read.
#[derive(Debug)]
pub enum FetchFailure {
    /// A response that was not 2xx; a redirect counts, as none is followed.
    Status(u16),
    /// The body is bigger than the cap.
    TooLarge,
    /// The request failed before or while reading the response.
    Transport(reqwest::Error),
}

/// The client for Lyra: no redirects, a 5 s timeout, and [`USER_AGENT`].
/// Separate from the shared client, which follows redirects and has another
/// identity.
pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .user_agent(USER_AGENT)
            .build()
            .expect("a client with only these settings always builds")
    })
}

/// GET `url` and return the body as text, reading at most `max_bytes`.
///
/// `url` must be one this module built. Anything but a 2xx is a
/// [`FetchFailure::Status`]. A `Content-Length` over the cap is refused
/// before the body is read, and a body without one (or with a wrong one) is
/// read in chunks and abandoned the moment it passes the cap.
pub(crate) async fn get_text(url: &str, max_bytes: usize) -> Result<String, FetchFailure> {
    let mut response = client()
        .get(url)
        .send()
        .await
        .map_err(FetchFailure::Transport)?;
    let status = response.status();
    if !status.is_success() {
        return Err(FetchFailure::Status(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(FetchFailure::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(FetchFailure::Transport)? {
        if body.len() + chunk.len() > max_bytes {
            return Err(FetchFailure::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// The preview page's address. `segment` is a [`ListingKind::segment`] or
/// `"track"`, and `id` a validated path id.
pub(crate) fn preview_url(segment: &str, id: &str) -> String {
    format!("https://{LYRA_HOST}/{segment}/{id}")
}

/// Fetch and read the preview page for `segment`/`id`. `Ok(None)` when the
/// page came back but is not a preview (the app shell).
pub(crate) async fn fetch_preview(
    segment: &str,
    id: &str,
) -> Result<Option<Preview>, FetchFailure> {
    let html = get_text(&preview_url(segment, id), PREVIEW_MAX_BYTES).await?;
    Ok(parse_preview(&html))
}

/// What a Lyra link comes to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LyraResolution {
    /// One song.
    Song(Hint),
    /// The songs of an album or playlist.
    Listing(Vec<Hint>),
    /// A listing Lyra imported from Spotify: the `open.spotify.com` URL to
    /// resolve in its place.
    Spotify(String),
}

/// The longest listing name shown in a reply, in characters.
const NAME_MAX: usize = 100;

/// The longest listing detail ("15 tracks") shown in a reply, in characters.
const DETAIL_MAX: usize = 40;

/// The song a preview names: its title, by the artist in its description when
/// there is one. `None` for anything that is not a song.
pub(crate) fn song_hint(preview: &Preview) -> Option<Hint> {
    if preview.kind != PreviewKind::Song || preview.title.trim().is_empty() {
        return None;
    }
    Some(Hint {
        title: preview.title.clone(),
        artists: preview.description.iter().cloned().collect(),
        ..Hint::default()
    })
}

/// The refusal for a listing whose songs Lyra does not share. Names the list
/// when Lyra's preview did. That text is clipped first and escaped second, so
/// the cut cannot fall between a backslash and what it escapes.
pub(crate) fn unreadable_listing(preview: Option<Preview>) -> CrackedError {
    match preview {
        Some(preview) => CrackedError::LyraListingUnreadable {
            name: escape(&clip(&preview.title, NAME_MAX)),
            detail: escape(&clip(
                preview.description.as_deref().unwrap_or(""),
                DETAIL_MAX,
            )),
        },
        None => CrackedError::Other(LYRA_LISTING_UNREADABLE),
    }
}

/// The `open.spotify.com` URL for a Spotify-sourced listing. `id` has
/// already been validated as 22 alphanumerics.
pub(crate) fn spotify_url(kind: ListingKind, id: &str) -> String {
    format!("https://open.spotify.com/{}/{id}", kind.segment())
}

/// Turn a Lyra link into searches, or into the Spotify link it came from.
///
/// # Errors
/// A link that names nothing playable, a listing Lyra does not share, an
/// empty listing, or a lookup that failed. Failures are logged and the user
/// is told [`LYRA_LOOKUP_FAILED`].
pub async fn resolve_lyra(url: &str, limit: u64) -> Result<LyraResolution, CrackedError> {
    let lookup_failed = || CrackedError::Other(LYRA_LOOKUP_FAILED);
    match parse_lyra_url(url).ok_or(CrackedError::Other(LYRA_UNSUPPORTED_KIND))? {
        LyraLink::Track { code } => {
            let request = preview_url("track", &code);
            let preview = match fetch_preview("track", &code).await {
                Ok(preview) => preview,
                Err(failure) => {
                    tracing::warn!("lyra: {url}: fetching {request} failed: {failure:?}");
                    return Err(lookup_failed());
                },
            };
            match preview.as_ref().and_then(song_hint) {
                Some(song) => Ok(LyraResolution::Song(song)),
                None => {
                    tracing::warn!("lyra: {url}: {request} is not a readable song: {preview:?}");
                    Err(lookup_failed())
                },
            }
        },
        LyraLink::Listing {
            kind,
            origin: Some(Origin::Deezer(id)),
            ..
        } => match deezer::listing_hints(kind, id, limit).await {
            Ok(songs) => Ok(LyraResolution::Listing(songs)),
            Err(DeezerFailure::Api { code: 800, .. }) => {
                Err(CrackedError::Other(LYRA_NOTHING_PLAYABLE))
            },
            Err(failure) => {
                tracing::warn!(
                    "lyra: {url}: reading {} failed: {failure:?}",
                    deezer::tracks_url(kind, id, 0)
                );
                Err(lookup_failed())
            },
        },
        LyraLink::Listing {
            kind,
            origin: Some(Origin::Spotify(id)),
            ..
        } => Ok(LyraResolution::Spotify(spotify_url(kind, &id))),
        LyraLink::Listing {
            kind,
            id,
            origin: None,
        } => {
            // Only to name the list in the refusal, so a failed fetch is
            // simply a refusal without the name.
            let preview = fetch_preview(kind.segment(), &id).await.ok().flatten();
            Err(unreadable_listing(preview))
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        parse_lyra_url, parse_preview, preview_url, resolve_lyra, song_hint, spotify_url,
        unreadable_listing, ListingKind, LyraLink, LyraResolution, Origin, Preview, PreviewKind,
        USER_AGENT,
    };
    use crack_common::messages::{LYRA_LISTING_UNREADABLE, LYRA_UNSUPPORTED_KIND};

    const T: &str = "https://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg";

    #[test]
    fn a_track_link_parses_to_its_code() {
        for url in [T.to_string(), format!("{T}/"), format!("{T}?utm=x#frag")] {
            assert_eq!(
                parse_lyra_url(&url),
                Some(LyraLink::Track {
                    code: "6526b1OpKSQUsQSkqRlgUg".into()
                }),
                "{url}"
            );
        }
    }

    #[test]
    fn an_album_link_names_its_deezer_source() {
        assert_eq!(
            parse_lyra_url("https://listen.lyramusic.app/album/b2f89df4d5af5d4bfa66ae566bc1c2da?providerType=deezer&providerId=8497029"),
            Some(LyraLink::Listing {
                kind: ListingKind::Album,
                id: "b2f89df4d5af5d4bfa66ae566bc1c2da".into(),
                origin: Some(Origin::Deezer(8_497_029)),
            })
        );
    }

    #[test]
    fn a_playlist_link_names_its_spotify_source() {
        assert_eq!(
            parse_lyra_url("https://listen.lyramusic.app/playlist/abc123?providerType=spotify&providerId=37i9dQZF1DXcBWIGoYBM5M"),
            Some(LyraLink::Listing {
                kind: ListingKind::Playlist,
                id: "abc123".into(),
                origin: Some(Origin::Spotify("37i9dQZF1DXcBWIGoYBM5M".into())),
            })
        );
    }

    #[test]
    fn a_shared_playlist_has_no_origin() {
        assert_eq!(
            parse_lyra_url("https://listen.lyramusic.app/playlist/43fXy9w9PuTpNEVwnwNrYB"),
            Some(LyraLink::Listing {
                kind: ListingKind::Playlist,
                id: "43fXy9w9PuTpNEVwnwNrYB".into(),
                origin: None,
            })
        );
    }

    #[test]
    fn an_origin_that_does_not_validate_is_dropped_not_trusted() {
        let base = "https://listen.lyramusic.app/album/abc";
        for query in [
            "providerType=deezer&providerId=-1",
            "providerType=deezer&providerId=12abc",
            "providerType=deezer&providerId=99999999999999999999999",
            "providerType=deezer&providerId=",
            "providerType=deezer",
            "providerType=DEEZER&providerId=8497029",
            "providerType=spotify&providerId=too-short",
            "providerType=spotify&providerId=37i9dQZF1DXcBWIGoYBM5M/../x",
            "providerType=youtube&providerId=PL123",
            "providerType=internal&providerId=abc",
        ] {
            assert_eq!(
                parse_lyra_url(&format!("{base}?{query}")),
                Some(LyraLink::Listing {
                    kind: ListingKind::Album,
                    id: "abc".into(),
                    origin: None
                }),
                "{query}"
            );
        }
    }

    #[test]
    fn what_cannot_be_played_does_not_parse() {
        for url in [
            "https://listen.lyramusic.app/",
            "https://listen.lyramusic.app/track/",
            "https://listen.lyramusic.app/track/has space",
            "https://listen.lyramusic.app/track/a/b",
            "https://listen.lyramusic.app/artist/6526b1OpKSQUsQSkqRlgUg",
            "https://listen.lyramusic.app/user/abc",
            "https://listen.lyramusic.app/radio/abc",
            "https://listen.lyramusic.app/podcast/abc",
            "https://listen.lyramusic.app/jam/abc",
            "https://listen.lyramusic.app/auth/magic",
            "https://listen.lyramusic.app.evil.example/track/6526b1OpKSQUsQSkqRlgUg",
            "https://open.spotify.com/track/6526b1OpKSQUsQSkqRlgUg",
            "not a url",
        ] {
            assert_eq!(parse_lyra_url(url), None, "{url}");
        }
    }

    const TRACK_PAGE: &str = r#"<!DOCTYPE html><html><head><meta charset="utf-8">
<title>Gypsy Woman (She&#39;s Homeless) (House Kitsun&#233; America) - Lyra Music</title>
<meta property="og:title" content="Gypsy Woman (She&#39;s Homeless) (House Kitsun&#233; America)" />
<meta property="og:description" content="Mija" />
<meta property="og:url" content="https://listen.lyramusic.app/track/4qL7EdENf139iYVf0LBI0s" />
<meta property="og:type" content="music.song" />
<meta property="og:site_name" content="Lyra Music" /></head><body></body></html>"#;

    const PLAYLIST_PAGE: &str = r#"<!DOCTYPE html><html><head><meta charset="utf-8">
<title>Men Among The Ruins - Lyra Music</title>
<meta property="og:title" content="Men Among The Ruins" />
<meta property="og:description" content="15 tracks" />
<meta property="og:type" content="music.playlist" /></head><body></body></html>"#;

    // What a browser, or a crawler Lyra does not recognise, is served.
    const APP_SHELL: &str = r##"<!doctype html><html lang="en"><head><base href="/"/><meta charset="UTF-8"/>
<meta name="theme-color" content="#000000"/><title>Lyra Music</title>
<script defer="defer" src="/static/js/main.714e9e01.js"></script></head><body><div id="root"></div></body></html>"##;

    #[test]
    fn a_track_preview_gives_title_and_artist_with_entities_decoded() {
        assert_eq!(
            parse_preview(TRACK_PAGE),
            Some(Preview {
                title: "Gypsy Woman (She's Homeless) (House Kitsuné America)".into(),
                description: Some("Mija".into()),
                kind: PreviewKind::Song,
            })
        );
    }

    #[test]
    fn a_playlist_preview_gives_its_name_and_size() {
        assert_eq!(
            parse_preview(PLAYLIST_PAGE),
            Some(Preview {
                title: "Men Among The Ruins".into(),
                description: Some("15 tracks".into()),
                kind: PreviewKind::Playlist,
            })
        );
    }

    #[test]
    fn the_app_shell_and_junk_are_not_a_preview() {
        for html in [
            APP_SHELL,
            "",
            "not html at all",
            r#"<meta property="og:title" content="   " />"#,
        ] {
            assert_eq!(parse_preview(html), None, "{html}");
        }
    }

    #[test]
    fn an_unknown_or_missing_type_is_other_and_a_blank_description_is_none() {
        let page = r#"<meta property="og:title" content="X" /><meta property="og:description" content="" />"#;
        assert_eq!(
            parse_preview(page),
            Some(Preview {
                title: "X".into(),
                description: None,
                kind: PreviewKind::Other
            })
        );
    }

    #[test]
    fn the_user_agent_names_the_bot_and_the_crawler_it_resembles() {
        assert!(USER_AGENT.starts_with("Mozilla/5.0 (compatible; cracktunes/"));
        assert!(USER_AGENT.ends_with("; like Discordbot)"));
    }

    #[test]
    fn a_preview_url_is_built_on_the_fixed_host() {
        assert_eq!(
            preview_url("track", "6526b1OpKSQUsQSkqRlgUg"),
            "https://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg"
        );
    }

    #[test]
    fn awkward_ids_are_rejected_or_accepted_exactly() {
        let album = "https://listen.lyramusic.app/album/abc";
        let origin = |query: &str| match parse_lyra_url(&format!("{album}?{query}")) {
            Some(LyraLink::Listing { origin, .. }) => origin,
            other => panic!("{query}: not a listing: {other:?}"),
        };
        // A sign or a non-ASCII digit is not a Deezer id.
        assert_eq!(origin("providerType=deezer&providerId=+5"), None);
        assert_eq!(origin("providerType=deezer&providerId=%2B5"), None);
        assert_eq!(origin("providerType=deezer&providerId=\u{663}"), None);
        assert_eq!(
            origin("providerType=deezer&providerId=18446744073709551615"),
            Some(Origin::Deezer(u64::MAX))
        );
        // A repeated key is last-wins.
        assert_eq!(
            origin("providerType=deezer&providerId=x&providerId=1"),
            Some(Origin::Deezer(1))
        );
        assert_eq!(
            origin("providerType=deezer&providerId=1&providerId=x"),
            None
        );

        let id64 = "a".repeat(64);
        let id65 = "a".repeat(65);
        assert_eq!(
            parse_lyra_url(&format!("https://listen.lyramusic.app/track/{id64}")),
            Some(LyraLink::Track { code: id64 })
        );
        for url in [
            format!("https://listen.lyramusic.app/track/{id65}"),
            "https://listen.lyramusic.app/track//abc".to_string(),
            "https://listen.lyramusic.app/track/%41bc".to_string(),
        ] {
            assert_eq!(parse_lyra_url(&url), None, "{url}");
        }
    }

    fn preview(title: &str, description: Option<&str>, kind: PreviewKind) -> Preview {
        Preview {
            title: title.into(),
            description: description.map(Into::into),
            kind,
        }
    }

    #[test]
    fn a_song_preview_becomes_title_then_artist() {
        let text = |p: &Preview| song_hint(p).map(|song| song.search_text());
        assert_eq!(
            text(&preview(
                "More Than a Feeling",
                Some("Boston"),
                PreviewKind::Song
            ))
            .as_deref(),
            Some("More Than a Feeling Boston")
        );
        assert_eq!(
            text(&preview("--version", None, PreviewKind::Song)).as_deref(),
            Some("--version")
        );
        assert_eq!(
            song_hint(&preview(
                "Men Among The Ruins",
                Some("15 tracks"),
                PreviewKind::Playlist
            )),
            None
        );
        assert_eq!(song_hint(&preview("X", None, PreviewKind::Other)), None);
    }

    #[test]
    fn an_unreadable_listing_is_named_when_lyra_names_it() {
        let err = unreadable_listing(Some(preview(
            "Men Among The Ruins",
            Some("15 tracks"),
            PreviewKind::Playlist,
        )));
        assert_eq!(
            err.to_string(),
            "⚠️ **I can't read the songs in Men Among The Ruins (15 tracks) — Lyra doesn't share them.**\nIf it came from Spotify, paste the Spotify link instead."
        );
        assert_eq!(
            unreadable_listing(None).to_string(),
            LYRA_LISTING_UNREADABLE
        );
    }

    #[test]
    fn a_hostile_playlist_name_cannot_ping_link_or_flood() {
        let name = format!(
            "[click](https://evil.example) @everyone <@&1> **x**\n{}",
            "A".repeat(3000)
        );
        let text = unreadable_listing(Some(preview(
            &name,
            Some(&"9".repeat(500)),
            PreviewKind::Playlist,
        )))
        .to_string();
        assert!(!text.contains("[click](https://evil.example)"), "{text}");
        assert!(!text.contains("@everyone <@&1>"), "{text}");
        assert!(!text.contains("\nAAAA"), "{text}");
        assert!(text.chars().count() < 500, "{} chars", text.chars().count());
    }

    #[test]
    fn a_spotify_origin_becomes_an_open_spotify_url() {
        assert_eq!(
            spotify_url(ListingKind::Playlist, "37i9dQZF1DXcBWIGoYBM5M"),
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"
        );
        assert_eq!(
            spotify_url(ListingKind::Album, "1XkGORuUX2QGOEIL4EbJKm"),
            "https://open.spotify.com/album/1XkGORuUX2QGOEIL4EbJKm"
        );
    }

    #[tokio::test]
    async fn links_that_need_no_request_resolve_without_one() {
        // Neither of these may touch the network: one has nothing to fetch, the
        // other hands a Spotify URL to the caller.
        assert_eq!(
            resolve_lyra("https://listen.lyramusic.app/artist/abc", 300)
                .await
                .unwrap_err()
                .to_string(),
            LYRA_UNSUPPORTED_KIND
        );
        assert_eq!(
            resolve_lyra("https://listen.lyramusic.app/playlist/abc?providerType=spotify&providerId=37i9dQZF1DXcBWIGoYBM5M", 300).await.unwrap(),
            LyraResolution::Spotify("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M".into())
        );
    }
}
