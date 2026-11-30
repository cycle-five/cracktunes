# Lyra Music links (v0.49.0) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A `listen.lyramusic.app` link pasted into `/play` or `/gp submit` plays what it points at when Lyra makes that knowable, and gets a specific reply when it does not.

**Architecture:** `crack-types` recognises the host and returns a new `QueryType::LyraLink`, a promise that an entry point resolves it, exactly as `SpotifyLink` works today. `crack-music/src/sources/lyra.rs` parses the link and resolves it: a track from Lyra's link-preview page, an album or playlist from the source named in the URL (Deezer's public API in `sources/deezer.rs`, or the existing Spotify path). The two entry points (`query_type_from_url`, `gp_submit`) call the resolver and turn the result into `Keywords` / `KeywordList`.

**Tech Stack:** Rust; `reqwest` (workspace), `url`, `serde`; `scraper` 0.20 as a new direct dependency of `crack-music` (already in `Cargo.lock` through `rusty_ytdl`, so nothing new compiles).

**Spec:** `docs/superpowers/specs/2026-11-30-lyra-links-design.md`

## Global Constraints

- The only host that makes a link a Lyra link is `listen.lyramusic.app`, matched exactly on the parsed host, scheme `http` or `https`.
- Requests go to two fixed hosts only: `https://listen.lyramusic.app` and `https://api.deezer.com`. Every request URL is built from validated parts; the user's string and any URL found in a response (Deezer's `next`) are never fetched. Redirects are not followed.
- Timeout 5 s per request. Response bodies are capped: 256 KiB for a preview page, 2 MiB for a Deezer page.
- User-Agent, exactly: `Mozilla/5.0 (compatible; cracktunes/<CARGO_PKG_VERSION of crack-music>; like Discordbot)`.
- A Lyra URL never reaches yt-dlp and never becomes a `VideoLink`.
- Never call Lyra's own API (`api.lyramusic.app`, `/proxy/api/`); never guess a playlist from its name or art.
- A Deezer id is a `u64`. A Spotify id is 22 characters of `[0-9A-Za-z]`. A Lyra path id is 1–64 characters of `[0-9A-Za-z]`. Anything else is rejected before a URL is built.
- Search queries are `"{title} {artist}"`, title first.
- No new `Source` metrics label.
- User-facing strings live in `crack-common/src/messages.rs`; log lines stay where they are written.
- Text read from Lyra or Deezer that is shown in a Discord reply goes through `crack_common::format::escape` and `crack_common::format::clip`.
- Rust serialization rule (owner's global): typed serde structs, no `serde_json::json!` / `Value`.
- No test touches the network.
- Imports are explicit, no globs outside tests (clippy enforces it). `#[expect]` over `#[allow]`.
- Run every local `cargo test` / `nextest` / `clippy` inside `systemd-run --user --scope --quiet -p MemoryMax=12G -p MemorySwapMax=0 -p OOMPolicy=continue -- bash <script>` (put the commands in a script file; `systemd-run` expands `$VAR`). Never `cargo clean`. Never `git add -A`; add files by name.
- Every commit ends with exactly this trailer and no other `Co-Authored-By`:
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Branch: `feat/lyra-links` (exists, holds the spec and this plan).

**Deviations from the spec (controller's calls, reported to the owner):**

1. `LyraLink` has two variants, not three. An unsupported kind (artist, user, radio, podcast, jam, anything unknown) makes `parse_lyra_url` return `None`, and every `None` gets the one "can't play that kind" reply. The reply never named the kind, so the third variant carried nothing.
2. `/gp submit` gets its own one-song refusal (`LYRA_GP_ONE_SONG`) instead of rewording the Spotify one, which stays as it is.
3. Deezer is read only through `/{kind}/{id}/tracks?index=N&limit=100`: one response shape for albums and playlists, and paging by an index we compute.

## Review Focus

1. A playlist name from Lyra containing markdown, a masked link, `@everyone` or 2,000 characters → the reply shows it escaped and clipped, pings nobody. (Task 5)
2. Lyra answers with the empty app shell (its crawler list changed), a 404, a 500, a redirect, or nothing for 5 s → the "couldn't read that Lyra link" reply and one WARN line; never yt-dlp. (Tasks 3, 5)
3. Deezer reports a `total` larger than what it serves, or keeps serving full pages forever → the listing stops at the playlist limit after a bounded number of requests. (Task 4)
4. Look-alike and awkward links: `listen.lyramusic.app.evil.example`, an upper-case host, a trailing slash, a `#fragment`, `providerType=DEEZER`, a `providerId` that is negative, non-numeric or longer than a `u64` → the first is not a Lyra link; the rest parse or fall back to "no origin", none panics. (Tasks 1, 2)
5. `/gp submit` with an album or playlist link → refused with no network request at all. (Task 5)

---

### Task 1: `QueryType::LyraLink`, recognised and refused everywhere below the entry points

**Files:**
- Modify: `crack-types/src/lib.rs` (next to `SPOTIFY_HOSTS`, `is_spotify_url`, `impl FromStr for QueryType`, `build_query_base`, tests)
- Modify: `crack-common/src/messages.rs` (after `SPOTIFY_GP_ONE_SONG`)
- Modify: `crack-music/src/music/query.rs` (`From<NewQueryType>`, `unresolved_spotify_link`, and every `QueryType::SpotifyLink` arm: lines ~73, 182, 212, 342, 432, 470)
- Modify: `crack-core/src/music/query_modes.rs:179,263`, `crack-core/src/music/queue_logged.rs:49`, `crack-core/src/music/mod.rs` (re-export)
- Modify: any other site the compiler reports as a non-exhaustive match

**Interfaces:**
- Produces:
  - `crack_types::LYRA_HOST: &str = "listen.lyramusic.app"`
  - `crack_types::is_lyra_url(s: &str) -> bool`
  - `crack_types::QueryType::LyraLink(String)`; `QueryType::from_str` returns it for a Lyra URL, checked after Spotify and before the generic URL case; `build_query_base` returns `Some(url)`.
  - `crack_common::messages::LYRA_LOOKUP_FAILED`
  - `crack_music::music::query::unresolved_lyra_link(url: &str) -> CrackedError`, re-exported from `crack_core::music` beside `unresolved_spotify_link`.

- [ ] **Step 1: Write the failing tests** in `crack-types/src/lib.rs` `mod tests`:

```rust
#[test]
fn lyra_urls_are_recognised() {
    for url in [
        "https://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg",
        "https://listen.lyramusic.app/playlist/43fXy9w9PuTpNEVwnwNrYB",
        "https://listen.lyramusic.app/album/b2f89df4d5af5d4bfa66ae566bc1c2da?providerType=deezer&providerId=8497029",
        "https://LISTEN.LYRAMUSIC.APP/track/6526b1OpKSQUsQSkqRlgUg",
        "http://listen.lyramusic.app/artist/abc",
    ] {
        assert!(is_lyra_url(url), "should be a Lyra link: {url}");
        assert!(
            matches!(QueryType::from_str(url), Ok(QueryType::LyraLink(_))),
            "should parse to LyraLink: {url}"
        );
    }
}

#[test]
fn non_lyra_urls_are_not_claimed() {
    for url in [
        "https://listen.lyramusic.app.evil.example/track/6526b1OpKSQUsQSkqRlgUg",
        "https://lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg",
        "https://www.youtube.com/watch?v=abc&title=listen.lyramusic.app",
        "ftp://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg",
        "listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg",
    ] {
        assert!(!is_lyra_url(url), "should not be a Lyra link: {url}");
    }
}
```

and in `crack-core/src/music/queue_logged.rs` tests (create the module if the file has none):

```rust
#[test]
fn an_unresolved_lyra_link_counts_as_other() {
    let query = QueryType::LyraLink("https://listen.lyramusic.app/track/x".into());
    assert_eq!(source_of(&query), Source::Other);
}
```

- [ ] **Step 2: Run** `cargo nextest run -p crack-types lyra` — expect a compile failure (`is_lyra_url`, `LyraLink` not found).

- [ ] **Step 3: Implement.**
  - `is_lyra_url`: `url::Url::parse`, scheme `http` or `https`, `host_str() == Some(LYRA_HOST)` (`Url` lower-cases the host).
  - Add the variant with a doc comment modelled on `SpotifyLink`'s; update the arrow diagram above the enum.
  - `LYRA_LOOKUP_FAILED = "⚠️ **I couldn't read that Lyra link.**\nSearch for the track by name and I'll play it."`
  - `unresolved_lyra_link`: `tracing::error!("lyra link reached playback unresolved: {url}")`, returns `CrackedError::Other(LYRA_LOOKUP_FAILED)`.
  - Every site that has a `SpotifyLink` arm gets a `LyraLink` arm doing the same thing with the Lyra function; the download arm at `query.rs:212` returns `CrackedError::Other("Download not valid with Lyra links.")`. `source_of` gets `QueryType::LyraLink(_) => Source::Other`.
  - Do not touch `query_type_from_url` or `gp_submit` yet; a Lyra URL still reaches the yt-dlp branch there until Task 5.

- [ ] **Step 4: Run** `cargo nextest run -p crack-types -p crack-music -p crack-core lyra` (pass) and `cargo clippy --workspace --all-targets` (no new warnings; the workspace compiles, which is what proves every match site was found).

- [ ] **Step 5: Commit** — `feat(types): recognise Lyra Music links as their own query type`

---

### Task 2: The Lyra link parser

**Files:**
- Create: `crack-music/src/sources/lyra.rs`
- Modify: `crack-music/src/sources/mod.rs` (`pub mod lyra;`)

**Interfaces:**
- Consumes: `crack_types::is_lyra_url`.
- Produces:

```rust
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListingKind { Album, Playlist }
impl ListingKind { pub fn segment(self) -> &'static str }   // "album" | "playlist"

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Origin { Deezer(u64), Spotify(String) }

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LyraLink {
    Track { code: String },
    Listing { kind: ListingKind, id: String, origin: Option<Origin> },
}

pub fn parse_lyra_url(input: &str) -> Option<LyraLink>
```

- [ ] **Step 1: Write the failing tests** in `lyra.rs` `mod tests`:

```rust
const T: &str = "https://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg";

#[test]
fn a_track_link_parses_to_its_code() {
    for url in [T.to_string(), format!("{T}/"), format!("{T}?utm=x#frag")] {
        assert_eq!(
            parse_lyra_url(&url),
            Some(LyraLink::Track { code: "6526b1OpKSQUsQSkqRlgUg".into() }),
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
            Some(LyraLink::Listing { kind: ListingKind::Album, id: "abc".into(), origin: None }),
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
```

`providerType` is matched case-sensitively on purpose: the app only ever writes it lower-case, and an unknown value must fall back to "no origin", not be guessed at.

- [ ] **Step 2: Run** `cargo nextest run -p crack-music lyra` — expect a compile failure.

- [ ] **Step 3: Implement `parse_lyra_url`.** `is_lyra_url` first, then exactly two non-empty path segments (a trailing slash is not a segment). The id segment must be 1–64 characters of ASCII alphanumerics. The origin is read from `query_pairs()`.

- [ ] **Step 4: Run** `cargo nextest run -p crack-music lyra` — pass. Clippy on `crack-music`.

- [ ] **Step 5: Commit** — `feat(music): parse Lyra Music links`

---

### Task 3: Reading Lyra's link-preview page

**Files:**
- Modify: `crack-music/Cargo.toml` (`scraper = "0.20"`), `Cargo.lock` (must gain no new package: `git diff --stat Cargo.lock` shows only the `crack-music` dependency line)
- Modify: `crack-music/src/sources/lyra.rs`

**Interfaces:**
- Consumes: `ListingKind::segment`.
- Produces:

```rust
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PreviewKind { Song, Playlist, Other }

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Preview { pub title: String, pub description: Option<String>, pub kind: PreviewKind }

pub fn parse_preview(html: &str) -> Option<Preview>          // None when there is no non-empty og:title
pub const USER_AGENT: &str                                   // the Global Constraints value
pub(crate) fn client() -> &'static reqwest::Client           // OnceLock; rustls, redirect::Policy::none(), 5 s timeout, USER_AGENT
pub(crate) async fn get_text(url: &str, max_bytes: usize) -> Result<String, FetchFailure>
pub(crate) fn preview_url(segment: &str, id: &str) -> String // "https://listen.lyramusic.app/{segment}/{id}"
pub(crate) async fn fetch_preview(segment: &str, id: &str) -> Result<Option<Preview>, FetchFailure>

#[derive(Debug)]
pub(crate) enum FetchFailure { Status(u16), TooLarge, Transport(reqwest::Error) }
```

`get_text` returns `Status` for anything that is not 2xx (a 3xx included, since redirects are off), and `TooLarge` when `Content-Length` or the bytes read so far exceed `max_bytes`. `fetch_preview` uses a 256 KiB cap.

- [ ] **Step 1: Write the failing tests** in `lyra.rs` `mod tests`. The fixtures are what Lyra served on 2026-11-30:

```rust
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
const APP_SHELL: &str = r#"<!doctype html><html lang="en"><head><base href="/"/><meta charset="UTF-8"/>
<meta name="theme-color" content="#000000"/><title>Lyra Music</title>
<script defer="defer" src="/static/js/main.714e9e01.js"></script></head><body><div id="root"></div></body></html>"#;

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
    for html in [APP_SHELL, "", "not html at all", r#"<meta property="og:title" content="   " />"#] {
        assert_eq!(parse_preview(html), None, "{html}");
    }
}

#[test]
fn an_unknown_or_missing_type_is_other_and_a_blank_description_is_none() {
    let page = r#"<meta property="og:title" content="X" /><meta property="og:description" content="" />"#;
    assert_eq!(
        parse_preview(page),
        Some(Preview { title: "X".into(), description: None, kind: PreviewKind::Other })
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
```

- [ ] **Step 2: Run** `cargo nextest run -p crack-music lyra` — expect a compile failure.

- [ ] **Step 3: Implement.** `parse_preview` with `scraper` (`meta[property="og:title"]` and so on; `scraper` decodes entities); values are trimmed. `og:type` `music.song` → `Song`, `music.playlist` → `Playlist`, anything else → `Other`. `USER_AGENT` via `concat!` and `env!("CARGO_PKG_VERSION")`.

- [ ] **Step 4: Run** `cargo nextest run -p crack-music lyra` — pass. Clippy on `crack-music`.

- [ ] **Step 5: Commit** — `feat(music): read Lyra's link-preview page`

---

### Task 4: A Deezer album or playlist as searches

**Files:**
- Create: `crack-music/src/sources/deezer.rs`
- Modify: `crack-music/src/sources/mod.rs` (`pub mod deezer;`)

**Interfaces:**
- Consumes: `lyra::get_text`, `lyra::FetchFailure`, `lyra::ListingKind`.
- Produces:

```rust
pub const PAGE_SIZE: u32 = 100;

#[derive(Debug, Deserialize)]
pub struct TracksPage { pub data: Vec<DeezerTrack>, #[serde(default)] pub total: u32 }
#[derive(Debug, Deserialize)]
pub struct DeezerTrack { pub title: String, pub artist: DeezerArtist }
#[derive(Debug, Deserialize)]
pub struct DeezerArtist { pub name: String }

#[derive(Debug)]
pub enum DeezerFailure {
    /// Deezer answered `{"error": …}`; `code` 800 is "no data" (no such id).
    Api { code: i64, message: String },
    Unreadable(serde_json::Error),
    Fetch(FetchFailure),
}

pub fn tracks_url(kind: ListingKind, id: u64, index: u32) -> String
// "https://api.deezer.com/{album|playlist}/{id}/tracks?index={index}&limit=100"
pub fn parse_tracks_page(raw: &str) -> Result<TracksPage, DeezerFailure>
pub(crate) async fn collect_pages<F, Fut>(limit: u64, fetch: F) -> Result<Vec<DeezerTrack>, DeezerFailure>
    where F: FnMut(u32) -> Fut, Fut: Future<Output = Result<TracksPage, DeezerFailure>>
pub async fn listing_queries(kind: ListingKind, id: u64, limit: u64) -> Result<Vec<String>, DeezerFailure>
```

The wire type behind `parse_tracks_page` is a private `#[serde(untagged)]` enum with the error shape first; it is untagged because the format is Deezer's, not ours.

`collect_pages` calls `fetch(index)` with `index` = tracks collected so far, and stops at the first of: an empty page; `collected >= total` (when `total > 0`); `collected >= limit`; `limit / 100 + 1` requests made. The result is truncated to `limit`. `listing_queries` maps each track to `"{title} {artist}"` and drops a track whose title is blank.

- [ ] **Step 1: Write the failing tests** in `deezer.rs` `mod tests`:

```rust
// api.deezer.com/album/8497029/tracks?limit=2, 2026-11-30, trimmed to the fields read.
const PAGE: &str = r#"{"data":[
 {"id":84340025,"readable":true,"title":"More Than a Feeling","artist":{"id":3295,"name":"Boston"},"type":"track"},
 {"id":84340026,"readable":true,"title":"Peace of Mind","artist":{"id":3295,"name":"Boston"},"type":"track"}],
 "total":8,"next":"https://api.deezer.com/album/8497029/tracks?limit=2&index=2"}"#;

fn page(n: usize, total: u32) -> TracksPage {
    TracksPage {
        data: (0..n)
            .map(|i| DeezerTrack { title: format!("t{i}"), artist: DeezerArtist { name: "a".into() } })
            .collect(),
        total,
    }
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
    assert!(matches!(parse_tracks_page(raw), Err(DeezerFailure::Api { code: 800, .. })));
    assert!(matches!(parse_tracks_page("<html>"), Err(DeezerFailure::Unreadable(_))));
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
    assert!(collect_pages(300, |_| async { Ok(page(0, 0)) }).await.unwrap().is_empty());
    let failed = collect_pages(300, |index| async move {
        if index == 0 { Ok(page(100, 250)) } else { Err(DeezerFailure::Api { code: 4, message: "Quota limit exceeded".into() }) }
    })
    .await;
    assert!(matches!(failed, Err(DeezerFailure::Api { code: 4, .. })));
}
```

- [ ] **Step 2: Run** `cargo nextest run -p crack-music deezer` — expect a compile failure.

- [ ] **Step 3: Implement.** `listing_queries` is `collect_pages(limit, |index| fetch one page with get_text(&tracks_url(kind, id, index), 2 MiB) and parse_tracks_page)`. Deezer's `next` field is not deserialized.

- [ ] **Step 4: Run** `cargo nextest run -p crack-music deezer` — pass. Clippy on `crack-music`.

- [ ] **Step 5: Commit** — `feat(music): read an album or playlist from Deezer's public API`

---

### Task 5: Resolve the link and wire `/play` and `/gp submit`

**Files:**
- Modify: `crack-common/src/messages.rs`, `crack-common/src/errors.rs` (variant, `Display`, the manual `PartialEq`, any other match the compiler reports)
- Modify: `crack-music/src/sources/lyra.rs` (resolver), `crack-music/src/music/query.rs` (`lyra_query`, next to `spotify_query`)
- Modify: `crack-core/src/music/mod.rs` (re-export `lyra_query`), `crack-core/src/music/query_modes.rs` (`query_type_from_url`), `crack-core/src/commands/music/gp/commands.rs` (`gp_submit`)

**Interfaces:**
- Consumes: everything Tasks 1–4 produce; `crack_music::music::query::spotify_query`, `ListingShortfall`; `crack_common::format::{escape, clip}`.
- Produces:

```rust
// crack-common/src/messages.rs
pub const LYRA_UNSUPPORTED_KIND: &str = "⚠️ **I can't play that kind of Lyra link.**\nTrack links work — open the song in Lyra, share it, and paste that link.";
pub const LYRA_LISTING_UNREADABLE: &str = "⚠️ **I can't read the songs in that Lyra list — Lyra doesn't share them.**\nIf it came from Spotify, paste the Spotify link instead.";
pub const LYRA_LISTING_UNREADABLE_PREFIX: &str = "⚠️ **I can't read the songs in";
pub const LYRA_LISTING_UNREADABLE_SUFFIX: &str = "— Lyra doesn't share them.**\nIf it came from Spotify, paste the Spotify link instead.";
pub const LYRA_NOTHING_PLAYABLE: &str = "⚠️ **Nothing playable at that link.**\nI couldn't find any songs in it.";
pub const LYRA_GP_ONE_SONG: &str = "⚠️ **That link is a whole album or playlist, and I need one song.**\nOpen it in Lyra, pick the track you want, and share that one.";

// crack-common/src/errors.rs — Display: "{PREFIX} {name} ({detail}) {SUFFIX}", or "{PREFIX} {name} {SUFFIX}" when detail is empty
CrackedError::LyraListingUnreadable { name: String, detail: String }

// crack-music/src/sources/lyra.rs
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LyraResolution { Song(String), Listing(Vec<String>), Spotify(String) }   // Spotify holds an open.spotify.com URL
pub(crate) fn song_query(preview: &Preview) -> Option<String>
pub(crate) fn unreadable_listing(preview: Option<Preview>) -> CrackedError
pub(crate) fn spotify_url(kind: ListingKind, id: &str) -> String
pub async fn resolve_lyra(url: &str, limit: u64) -> Result<LyraResolution, CrackedError>

// crack-music/src/music/query.rs
pub async fn lyra_query(url: &str, limit: u64) -> Result<(QueryType, Option<ListingShortfall>), CrackedError>
```

Behaviour, by what `parse_lyra_url` returns:

| Parsed | Result |
|---|---|
| `None` | `Err(Other(LYRA_UNSUPPORTED_KIND))`, no request |
| `Track` | `fetch_preview("track", code)`; `song_query` → `Song(q)`; a fetch failure, no preview, a preview that is not `Song`, or a blank title → `Err(Other(LYRA_LOOKUP_FAILED))` with one `tracing::warn!` naming the URL and the reason |
| `Listing`, `Deezer(id)` | `deezer::listing_queries(kind, id, limit)` → `Listing(queries)`; `Api { code: 800, .. }` → `Err(Other(LYRA_NOTHING_PLAYABLE))`; any other failure → `Err(Other(LYRA_LOOKUP_FAILED))` + WARN |
| `Listing`, `Spotify(id)` | `Spotify(spotify_url(kind, &id))`, no request here |
| `Listing`, no origin | `fetch_preview(kind.segment(), id)`, any failure treated as no preview; `Err(unreadable_listing(preview))` |

`song_query`: `"{title} {description}"` when the description is present, the title alone otherwise; `None` unless `kind == Song`. `unreadable_listing`: with a preview, `LyraListingUnreadable { name: escape(&clip(title, 100)), detail: escape(&clip(description or "", 40)) }` (clip first, so the cut can never land between an escaping backslash and the character it escapes); without one, `Other(LYRA_LISTING_UNREADABLE)`.

`lyra_query`: `Song(q)` → `Keywords(q)`; `Listing` of one → `Keywords`; of several → `KeywordList`; empty → `Err(Other(LYRA_NOTHING_PLAYABLE))`; `Spotify(url)` → `spotify_query(&url).await`. Shortfall is `None` except on the Spotify branch. Log one `info!` line with the kind and count, as `spotify_query` does.

- [ ] **Step 1: Write the failing tests.**

In `lyra.rs` `mod tests`:

```rust
fn preview(title: &str, description: Option<&str>, kind: PreviewKind) -> Preview {
    Preview { title: title.into(), description: description.map(Into::into), kind }
}

#[test]
fn a_song_preview_becomes_title_then_artist() {
    assert_eq!(
        song_query(&preview("More Than a Feeling", Some("Boston"), PreviewKind::Song)).as_deref(),
        Some("More Than a Feeling Boston")
    );
    assert_eq!(song_query(&preview("--version", None, PreviewKind::Song)).as_deref(), Some("--version"));
    assert_eq!(song_query(&preview("Men Among The Ruins", Some("15 tracks"), PreviewKind::Playlist)), None);
    assert_eq!(song_query(&preview("X", None, PreviewKind::Other)), None);
}

#[test]
fn an_unreadable_listing_is_named_when_lyra_names_it() {
    let err = unreadable_listing(Some(preview("Men Among The Ruins", Some("15 tracks"), PreviewKind::Playlist)));
    assert_eq!(
        err.to_string(),
        "⚠️ **I can't read the songs in Men Among The Ruins (15 tracks) — Lyra doesn't share them.**\nIf it came from Spotify, paste the Spotify link instead."
    );
    assert_eq!(unreadable_listing(None).to_string(), LYRA_LISTING_UNREADABLE);
}

#[test]
fn a_hostile_playlist_name_cannot_ping_link_or_flood() {
    let name = format!("[click](https://evil.example) @everyone <@&1> **x**\n{}", "A".repeat(3000));
    let text = unreadable_listing(Some(preview(&name, Some(&"9".repeat(500)), PreviewKind::Playlist))).to_string();
    assert!(!text.contains("[click](https://evil.example)"), "{text}");
    assert!(!text.contains("@everyone <@&1>"), "{text}");
    assert!(!text.contains("\nAAAA"), "{text}");
    assert!(text.chars().count() < 400, "{} chars", text.chars().count());
}

#[test]
fn a_spotify_origin_becomes_an_open_spotify_url() {
    assert_eq!(
        spotify_url(ListingKind::Playlist, "37i9dQZF1DXcBWIGoYBM5M"),
        "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"
    );
    assert!(crack_types::is_spotify_url(&spotify_url(ListingKind::Album, "1XkGORuUX2QGOEIL4EbJKm")));
}

#[tokio::test]
async fn links_that_need_no_request_resolve_without_one() {
    // Neither of these may touch the network: one has nothing to fetch, the
    // other hands a Spotify URL to the caller.
    assert_eq!(
        resolve_lyra("https://listen.lyramusic.app/artist/abc", 300).await,
        Err(CrackedError::Other(LYRA_UNSUPPORTED_KIND))
    );
    assert_eq!(
        resolve_lyra("https://listen.lyramusic.app/playlist/abc?providerType=spotify&providerId=37i9dQZF1DXcBWIGoYBM5M", 300).await,
        Ok(LyraResolution::Spotify("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M".into()))
    );
}
```

(If `CrackedError` cannot be compared with `assert_eq!` here, assert on `.to_string()` instead; do not weaken what is asserted.)

In `crack-core/src/commands/music/gp/commands.rs` tests (same module as `gp_spotify_query`):

```rust
#[tokio::test]
async fn gp_refuses_a_lyra_album_or_playlist_without_looking_it_up() {
    for url in [
        "https://listen.lyramusic.app/playlist/43fXy9w9PuTpNEVwnwNrYB",
        "https://listen.lyramusic.app/album/abc?providerType=deezer&providerId=8497029",
    ] {
        let err = gp_lyra_query(url).await.unwrap_err();
        assert_eq!(err.to_string(), LYRA_GP_ONE_SONG, "{url}");
    }
    let err = gp_lyra_query("https://listen.lyramusic.app/user/abc").await.unwrap_err();
    assert_eq!(err.to_string(), LYRA_UNSUPPORTED_KIND);
}
```

- [ ] **Step 2: Run** `cargo nextest run -p crack-music -p crack-core lyra` — expect a compile failure.

- [ ] **Step 3: Implement the resolver and `lyra_query`** as the table above says.

- [ ] **Step 4: Wire the entry points.**
  - `query_type_from_url`: a `Some("listen.lyramusic.app")` arm (use `crack_types::LYRA_HOST` in a guard) placed before `Some(other)`: `let (query, short) = lyra_query(url, ctx.data().bot_settings.get_playlist_limit()).await?; shortfall = short; Some(query)`.
  - `gp_submit`: a `QueryType::LyraLink(url)` arm beside the `SpotifyLink` one: `ctx.defer_ephemeral().await?` first, then `gp_lyra_query(&url).await?`.
  - `async fn gp_lyra_query(url: &str) -> CrackedResult<QueryType>`: `parse_lyra_url` first. `Listing` → `Err(Other(LYRA_GP_ONE_SONG))` and `None` → `Err(Other(LYRA_UNSUPPORTED_KIND))`, both before any request; `Track` → `lyra_query(url, 1)` and return its query.

- [ ] **Step 5: Run** `cargo nextest run -p crack-common -p crack-music -p crack-core lyra` — pass; `cargo clippy --workspace --all-targets` — no new warnings.

- [ ] **Step 6: Check it against the real thing, once, by hand** (not a test; say in the task report what each printed). With a scratch `#[ignore]`d test or a `cargo run --example` you delete afterwards, call `lyra_query` on:
  - `https://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg` → `Keywords("More Than a Feeling Boston")`
  - `https://listen.lyramusic.app/album/b2f89df4d5af5d4bfa66ae566bc1c2da?providerType=deezer&providerId=8497029` → `KeywordList` of 8, first `"More Than a Feeling Boston"`
  - `https://listen.lyramusic.app/playlist/43fXy9w9PuTpNEVwnwNrYB` → the named "can't read the songs in Men Among The Ruins (15 tracks)" error

  One request each. Nothing from this step is committed.

- [ ] **Step 7: Commit** — `feat: play Lyra Music links in /play and /gp submit`

---

### Task 6: Changelog, version, full gate

**Files:**
- Modify: `CHANGELOG.md`, the version files the previous bump touched (`git show --stat b31782a0 -- '*.toml' Cargo.lock CHANGELOG.md` lists them), `README.md` only if `grep -n -i 'spotify' README.md` shows a list of supported link sources.

- [ ] **Step 1: Changelog.** Under `## Unreleased`, then rename it to `## v0.49.0 (<date of the bump>)` with a new empty `## Unreleased` above:

```markdown
### Added

- **Lyra Music links.** `/play` and `/gp submit` now understand
  `listen.lyramusic.app` links. A track link plays the song. An album or
  playlist link plays when its address names where the music came from
  (Deezer or Spotify). A shared Lyra playlist can't be read, because Lyra
  doesn't publish its songs; the bot says so and suggests pasting the original
  Spotify link instead.
```

- [ ] **Step 2: Bump** `0.48.0` → `0.49.0` in the same files as `b31782a0`; `python3 scripts/check_changelog.py` passes.

- [ ] **Step 3: Full gate** — `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets` (no new warnings); `cargo nextest run --workspace` (plus the `db-tests` features if the local `pg` container is up; if it is not, run the non-DB subset and say which were skipped). `grep -rn 'api.lyramusic.app\|proxy/api' --include=*.rs crack-*/` prints nothing.

- [ ] **Step 4: Commit** — `v0.49.0: Lyra Music links`
