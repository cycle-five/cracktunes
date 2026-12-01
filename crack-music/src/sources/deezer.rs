//! Deezer's public API, read for the track list of an album or playlist.
//!
//! Some Lyra listings name a Deezer id; this turns that listing into
//! `"{title} {artist}"` search strings. Only `/{album|playlist}/{id}/tracks`
//! is used, with an `index` we compute: Deezer's own `next` link is never
//! fetched.

use crate::sources::lyra::{get_text, FetchFailure, ListingKind};
use serde::Deserialize;
use std::future::Future;

/// Tracks asked for per request.
pub const PAGE_SIZE: u32 = 100;

/// The most of one Deezer page we read.
const PAGE_MAX_BYTES: usize = 2 * 1024 * 1024;

/// One page of a listing's tracks.
#[derive(Debug, Deserialize)]
pub struct TracksPage {
    /// The tracks on this page.
    pub data: Vec<DeezerTrack>,
    /// How many tracks the whole listing has, when Deezer says.
    #[serde(default)]
    pub total: u32,
}

/// A track, with only the fields we read.
#[derive(Debug, Deserialize)]
pub struct DeezerTrack {
    /// The song's title.
    pub title: String,
    /// Who made it.
    pub artist: DeezerArtist,
}

/// A track's artist.
#[derive(Debug, Deserialize)]
pub struct DeezerArtist {
    /// The artist's name.
    pub name: String,
}

/// Why a listing could not be read.
#[derive(Debug)]
pub enum DeezerFailure {
    /// Deezer answered `{"error": …}`; `code` 800 is "no data" (no such id).
    Api {
        /// Deezer's error code.
        code: i64,
        /// Deezer's message.
        message: String,
    },
    /// The body was not a page and not an error.
    Unreadable(serde_json::Error),
    /// The request itself failed.
    Fetch(FetchFailure),
}

#[derive(Deserialize)]
struct ApiError {
    code: i64,
    #[serde(default)]
    message: String,
}

/// Deezer's wire format: a page, or an error object served with status 200.
/// Untagged because the shape is Deezer's, not ours; the error is tried first.
#[derive(Deserialize)]
#[serde(untagged)]
enum Reply {
    Error { error: ApiError },
    Page(TracksPage),
}

/// The URL of one page of a listing's tracks.
#[must_use]
pub fn tracks_url(kind: ListingKind, id: u64, index: u32) -> String {
    format!(
        "https://api.deezer.com/{}/{id}/tracks?index={index}&limit={PAGE_SIZE}",
        kind.segment()
    )
}

/// Read one page, turning Deezer's in-body error into a failure.
///
/// # Errors
/// [`DeezerFailure::Api`] for an error body, [`DeezerFailure::Unreadable`]
/// for anything else that is not a page.
pub fn parse_tracks_page(raw: &str) -> Result<TracksPage, DeezerFailure> {
    match serde_json::from_str::<Reply>(raw).map_err(DeezerFailure::Unreadable)? {
        Reply::Error { error } => Err(DeezerFailure::Api {
            code: error.code,
            message: error.message,
        }),
        Reply::Page(page) => Ok(page),
    }
}

/// Collect up to `limit` tracks, asking `fetch` for pages by index.
///
/// Stops at an empty page, at the listing's `total`, at `limit`, or after
/// `limit / 100 + 1` requests, so a lying `total` cannot loop.
pub(crate) async fn collect_pages<F, Fut>(
    limit: u64,
    mut fetch: F,
) -> Result<Vec<DeezerTrack>, DeezerFailure>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<TracksPage, DeezerFailure>>,
{
    let max_requests = limit / u64::from(PAGE_SIZE) + 1;
    let mut tracks: Vec<DeezerTrack> = Vec::new();
    let mut requests = 0;
    while requests < max_requests {
        let index = u32::try_from(tracks.len()).unwrap_or(u32::MAX);
        let page = fetch(index).await?;
        requests += 1;
        if page.data.is_empty() {
            break;
        }
        tracks.extend(page.data);
        let collected = tracks.len() as u64;
        if collected >= limit || (page.total > 0 && collected >= u64::from(page.total)) {
            break;
        }
    }
    tracks.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(tracks)
}

/// The searches for a Deezer album or playlist: `"{title} {artist}"` for each
/// of up to `limit` tracks, skipping any with a blank title.
///
/// # Errors
/// Any page failing fails the listing.
pub async fn listing_queries(
    kind: ListingKind,
    id: u64,
    limit: u64,
) -> Result<Vec<String>, DeezerFailure> {
    let tracks = collect_pages(limit, |index| async move {
        let raw = get_text(&tracks_url(kind, id, index), PAGE_MAX_BYTES)
            .await
            .map_err(DeezerFailure::Fetch)?;
        parse_tracks_page(&raw)
    })
    .await?;
    Ok(tracks.iter().filter_map(track_query).collect())
}

/// `"{title} {artist}"`, both trimmed. The title alone when the artist is
/// blank, and nothing when the title is: there is nothing to search for.
fn track_query(track: &DeezerTrack) -> Option<String> {
    let title = track.title.trim();
    let artist = track.artist.name.trim();
    match (title.is_empty(), artist.is_empty()) {
        (true, _) => None,
        (false, true) => Some(title.to_string()),
        (false, false) => Some(format!("{title} {artist}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // api.deezer.com/album/8497029/tracks?limit=2, 2026-11-30, trimmed to the fields read.
    const PAGE: &str = r#"{"data":[
 {"id":84340025,"readable":true,"title":"More Than a Feeling","artist":{"id":3295,"name":"Boston"},"type":"track"},
 {"id":84340026,"readable":true,"title":"Peace of Mind","artist":{"id":3295,"name":"Boston"},"type":"track"}],
 "total":8,"next":"https://api.deezer.com/album/8497029/tracks?limit=2&index=2"}"#;

    fn page(n: usize, total: u32) -> TracksPage {
        TracksPage {
            data: (0..n)
                .map(|i| DeezerTrack {
                    title: format!("t{i}"),
                    artist: DeezerArtist { name: "a".into() },
                })
                .collect(),
            total,
        }
    }

    fn track(title: &str, artist: &str) -> DeezerTrack {
        DeezerTrack {
            title: title.into(),
            artist: DeezerArtist {
                name: artist.into(),
            },
        }
    }

    #[test]
    fn a_track_becomes_title_then_artist_without_stray_spaces() {
        assert_eq!(
            track_query(&track("  Peace of Mind ", " Boston ")).as_deref(),
            Some("Peace of Mind Boston")
        );
        assert_eq!(
            track_query(&track("Peace of Mind", "  ")).as_deref(),
            Some("Peace of Mind")
        );
        assert_eq!(track_query(&track("   ", "Boston")), None);
    }

    #[test]
    fn a_tracks_page_parses() {
        let parsed = parse_tracks_page(PAGE).unwrap();
        assert_eq!(parsed.total, 8);
        assert_eq!(parsed.data[0].title, "More Than a Feeling");
        assert_eq!(parsed.data[1].artist.name, "Boston");
    }

    #[test]
    fn deezers_error_body_is_a_failure_even_though_the_status_was_200() {
        let raw = r#"{"error":{"type":"DataException","message":"no data","code":800}}"#;
        assert!(matches!(
            parse_tracks_page(raw),
            Err(DeezerFailure::Api { code: 800, .. })
        ));
        assert!(matches!(
            parse_tracks_page("<html>"),
            Err(DeezerFailure::Unreadable(_))
        ));
    }

    #[test]
    fn urls_are_built_from_the_kind_the_id_and_an_index_we_chose() {
        assert_eq!(
            tracks_url(ListingKind::Album, 8_497_029, 0),
            "https://api.deezer.com/album/8497029/tracks?index=0&limit=100"
        );
        assert_eq!(
            tracks_url(ListingKind::Playlist, 908_622_995, 100),
            "https://api.deezer.com/playlist/908622995/tracks?index=100&limit=100"
        );
    }

    #[tokio::test]
    async fn pages_are_followed_by_index_until_the_total_is_reached() {
        let mut asked = Vec::new();
        let got = collect_pages(300, |index| {
            asked.push(index);
            let n = if index < 200 { 100 } else { 50 };
            async move { Ok(page(n, 250)) }
        })
        .await
        .unwrap();
        assert_eq!(got.len(), 250);
        assert_eq!(asked, [0, 100, 200]);
    }

    #[tokio::test]
    async fn a_listing_stops_at_the_limit() {
        let mut calls = 0;
        let got = collect_pages(150, |_| {
            calls += 1;
            async { Ok(page(100, 5_000)) }
        })
        .await
        .unwrap();
        assert_eq!(got.len(), 150);
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn a_total_that_is_never_reached_cannot_loop_forever() {
        // Deezer claims 5,000 and serves one track per page, forever.
        let mut calls = 0u32;
        let got = collect_pages(300, |_| {
            calls += 1;
            async { Ok(page(1, 5_000)) }
        })
        .await
        .unwrap();
        assert!(calls <= 4, "{calls} requests");
        assert_eq!(got.len(), calls as usize);
    }

    #[tokio::test]
    async fn an_empty_first_page_is_an_empty_listing_and_a_failed_page_fails_the_listing() {
        assert!(collect_pages(300, |_| async { Ok(page(0, 0)) })
            .await
            .unwrap()
            .is_empty());
        let failed = collect_pages(300, |index| async move {
            if index == 0 {
                Ok(page(100, 250))
            } else {
                Err(DeezerFailure::Api {
                    code: 4,
                    message: "Quota limit exceeded".into(),
                })
            }
        })
        .await;
        assert!(matches!(failed, Err(DeezerFailure::Api { code: 4, .. })));
    }
}
