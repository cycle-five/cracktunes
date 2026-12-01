//! Lyra Music links.
//!
//! [Lyra Music](https://listen.lyramusic.app) is a web player that shares
//! tracks, albums and playlists as `listen.lyramusic.app` links. A Lyra link
//! carries no audio and no title, only an id, so this module is *resolution
//! only*: a link in, searches for the songs it names out. Lyra is never the
//! audio source; the songs are found by searching, as for Spotify links.
//!
//! What is here is the pure URL parser and its types. It does no I/O, and the
//! user's string is never fetched: every later request is built from the
//! validated parts a [`LyraLink`] holds.

use url::Url;

/// The only host that makes a link a Lyra link, matched exactly.
pub const LYRA_HOST: &str = "listen.lyramusic.app";

/// The longest path id accepted; anything longer is not a Lyra id.
const MAX_ID_LEN: usize = 64;

/// A Spotify id is always this many characters.
const SPOTIFY_ID_LEN: usize = 22;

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

#[cfg(test)]
mod tests {
    use super::{parse_lyra_url, ListingKind, LyraLink, Origin};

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
}
