# Query intake and Lyra Music links (v0.49.0) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One owner for "what did the user ask for, and how does it become playable" (`classify` → `resolve`), and Lyra Music links added through it.

**Architecture:** A new module `crack-music/src/intake.rs` holds a closed `Request` enum (what was asked), a pure `classify`, and two async resolvers: `resolve` for a queue (`/play`, `/get_metadata`) and `resolve_one` for exactly one song (`/gp submit`). `QueryType` loses its two asked-for variants and holds only what can be played. Lyra is then one more `Request` variant backed by `sources/lyra.rs` (link parser, preview-page reader, resolver) and `sources/deezer.rs` (Deezer's public API).

**Tech Stack:** Rust; `reqwest` (workspace), `url`, `serde`; `scraper` 0.20 as a new direct dependency of `crack-music` (already in `Cargo.lock` through `rusty_ytdl`, so nothing new compiles).

**Spec:** `docs/superpowers/specs/2026-11-30-lyra-links-design.md`

## Global Constraints

**Part 1 (Tasks 1–3, the refactor)**

- No behaviour change except the two the spec lists: a `cdn.discordapp.com` link with no attachment is an `OtherUrl` instead of a panic; in `/gp submit` an unparseable `http(s)://…` string is a search.
- `classify` reproduces `query_type_from_url`'s branching exactly. Only the host `www.youtube.com` is special-cased; `youtu.be`, `youtube.com`, `m.youtube.com` and `music.youtube.com` are `OtherUrl`. Do not "fix" this.
- `QueryType` keeps its name. `NewQueryType`, the `mode_*` methods, `check_banned_domains`, `crack-metrics` and `Source::from_host` are not redesigned; arms are only deleted.
- `crack-music/src/sources/spotify.rs`, `SpotifyTrack` and `SpotifyTrackTrait` stay (orphan modules are on the owner's hold list), even if nothing uses them afterwards.
- Refactor commits are prefixed `refactor:`.

**Part 2 (Tasks 4–7, Lyra)**

- The only host that makes a link a Lyra link is `listen.lyramusic.app`, matched exactly on the parsed host.
- Requests go to two fixed hosts only: `https://listen.lyramusic.app` and `https://api.deezer.com`. Every request URL is built from validated parts; the user's string and any URL found in a response (Deezer's `next`) are never fetched. Redirects are not followed.
- Timeout 5 s per request. Response bodies are capped: 256 KiB for a preview page, 2 MiB for a Deezer page.
- User-Agent, exactly: `Mozilla/5.0 (compatible; cracktunes/<CARGO_PKG_VERSION of crack-music>; like Discordbot)`.
- A Lyra URL never reaches yt-dlp and never becomes a `VideoLink`.
- Never call Lyra's own API (`api.lyramusic.app`, `/proxy/api/`); never guess a playlist from its name or art.
- A Deezer id is a `u64`. A Spotify id is 22 characters of `[0-9A-Za-z]`. A Lyra path id is 1–64 characters of `[0-9A-Za-z]`. Anything else is rejected before a URL is built.
- Search queries are `"{title} {artist}"`, title first.
- No new `Source` metrics label.
- Text read from Lyra or Deezer that is shown in a Discord reply goes through `crack_common::format::clip` and then `crack_common::format::escape`.

**Everywhere**

- User-facing strings live in `crack-common/src/messages.rs`; log lines stay where they are written.
- Rust serialization rule (owner's global): typed serde structs, no `serde_json::json!` / `Value`.
- No test touches the network.
- Imports are explicit, no globs outside tests (clippy enforces it). `#[expect]` over `#[allow]`.
- Run every local `cargo test` / `nextest` / `clippy` inside `systemd-run --user --scope --quiet -p MemoryMax=12G -p MemorySwapMax=0 -p OOMPolicy=continue -- bash <script>` (put the commands in a script file; `systemd-run` expands `$VAR`). Never `cargo clean`. Never `git add -A`; add files by name.
- Every commit ends with exactly this trailer and no other `Co-Authored-By`:
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Branch: `feat/lyra-links` (exists, holds the spec and this plan).

**Deviations from the spec (controller's calls, reported to the owner):**

1. `/gp submit` gets its own Lyra one-song refusal (`LYRA_GP_ONE_SONG`); the Spotify one is not reworded.
2. Deezer is read only through `/{kind}/{id}/tracks?index=N&limit=100`: one response shape for albums and playlists, and paging by an index we compute.

## Review Focus

1. A playlist name from Lyra containing markdown, a masked link, `@everyone` or 2,000 characters → the reply shows it escaped and clipped, pings nobody. (Task 7)
2. Lyra answers with the empty app shell (its crawler list changed), a 404, a 500, a redirect, or nothing for 5 s → the "couldn't read that Lyra link" reply and one WARN line; never yt-dlp. (Tasks 5, 7)
3. Deezer reports a `total` larger than what it serves, or keeps serving full pages forever → the listing stops at the playlist limit after a bounded number of requests. (Task 6)
4. Inputs the old code handled by accident: `artist: song` (parses as a URL with no host), an empty string, a `cdn.discordapp.com` link with no attachment, an upper-case scheme and host, look-alike hosts (`open.spotify.com.evil.example`, `listen.lyramusic.app.evil.example`) → classified as the tables say, none panics. (Tasks 1, 4, 7)
5. `/gp submit` with a Lyra album or playlist link → refused with no network request at all. (Task 7)

---

### Task 1: The intake module — `classify` and `resolve`, with `/play` moved onto them

**Files:**
- Create: `crack-music/src/intake.rs`
- Modify: `crack-music/src/lib.rs` (`pub mod intake;`)
- Modify: `crack-core/src/music/query_modes.rs` (`query_type_from_url`, lines ~363–492, and its imports)

**Interfaces:**
- Consumes: `crate::music::query::{spotify_query, ResolvedQuery, NewQueryType}`; `crack_types::{canonical_youtube_playlist_url, is_public_http_url, ytdl_for_url, QueryType}`; `crack_common::errors::{CrackedError, Error}`.
- Produces (all in `crack_music::intake`):

```rust
/// What the user asked for. Built by `classify`, consumed by `resolve`.
#[derive(Clone, Debug)]
pub enum Request {
    /// Not a link: search words.
    Search(String),
    /// A link whose host is exactly `www.youtube.com`. `raw` is the input, untouched.
    Youtube { raw: String, link: YoutubeLink },
    /// A Spotify URL (`open.spotify.com`, `play.spotify.com`, `spotify.link`) or a `spotify:` URI, unparsed.
    Spotify(String),
    /// A file uploaded with the command.
    Attachment(serenity::all::Attachment),
    /// Any other link that has a host.
    OtherUrl(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum YoutubeLink {
    /// A `list=` / `playlist=` id that validated; `canonical` is the rebuilt playlist URL.
    Playlist { canonical: String },
    /// A `list=` / `playlist=` that did not validate, and no `v=`.
    BadPlaylist,
    /// Everything else on the host.
    Video,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits { /// Most entries a listing that pages itself may return.
    pub playlist: u64 }

pub fn classify(input: &str, attachment: Option<serenity::all::Attachment>) -> Request
pub async fn resolve(request: Request, limits: Limits) -> Result<ResolvedQuery, Error>
```

`classify` is pure and total; its rules, in order (they are `query_type_from_url`'s, lines 381–484):

1. `url::Url::parse(input)` fails → `Search(input)`.
2. No host: starts with `spotify:` → `Spotify(input)`; otherwise `Search(input)`.
3. Host `open.spotify.com` | `play.spotify.com` | `spotify.link` → `Spotify(input)`.
4. Host `cdn.discordapp.com` **and** an attachment was given → `Attachment(file)`. With no attachment, fall through to rule 6.
5. Host `www.youtube.com` → `Youtube { raw: input, link }`: `canonical_youtube_playlist_url(input)` is `Some(c)` → `Playlist { canonical: c }`; else a `list` or `playlist` query key and no `v` key → `BadPlaylist`; else `Video`.
6. Any other host → `OtherUrl(input)`.

`resolve`:

| Request | Result |
|---|---|
| `Search(s)` | `Keywords(s)` |
| `Youtube`, `Playlist { canonical }` | `PlaylistLink(canonical)` |
| `Youtube`, `BadPlaylist` | `Err(CrackedError::InvalidPlaylist)` |
| `Youtube`, `Video` | `VideoLink(raw)` |
| `Spotify(raw)` | `spotify_query(&raw)`, shortfall passed through |
| `Attachment(file)` | `File(file)` |
| `OtherUrl(raw)` | not `is_public_http_url` → `Err(CrackedError::UrlNotAllowed)`; else `ytdl_for_url` + `aux_metadata()` → `NewYoutubeDl`, a metadata failure → `Err(CrackedError::AudioStream(e))` |

Shortfall is `None` everywhere but Spotify. Move the existing log lines and the 🔒 / 🪤 comments from `query_type_from_url` into the arm that now does that work.

- [ ] **Step 1: Write the failing tests** in `intake.rs` `mod tests`:

```rust
fn kind(input: &str) -> &'static str {
    match classify(input, None) {
        Request::Search(_) => "search",
        Request::Youtube { link: YoutubeLink::Video, .. } => "yt-video",
        Request::Youtube { link: YoutubeLink::Playlist { .. }, .. } => "yt-playlist",
        Request::Youtube { link: YoutubeLink::BadPlaylist, .. } => "yt-bad-playlist",
        Request::Spotify(_) => "spotify",
        Request::Attachment(_) => "attachment",
        Request::OtherUrl(_) => "other-url",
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
        ("https://www.youtube.com/watch?v=abc&title=spotify-rip", "yt-video"),
        ("https://www.youtube.com/playlist?list=PL0123456789", "yt-playlist"),
        ("https://www.youtube.com/watch?v=abc&list=PL0123456789", "yt-playlist"),
        ("https://www.youtube.com/watch?v=abc&list=--batch-file%3D%2Fproc%2Fself%2Fenviron", "yt-video"),
        ("https://www.youtube.com/playlist?list=--batch-file%3D%2Fproc%2Fself%2Fenviron", "yt-bad-playlist"),
        ("https://www.youtube.com/playlist?playlist=-x", "yt-bad-playlist"),
        // Only `www.youtube.com` is special-cased; the rest go to yt-dlp.
        ("https://youtu.be/dQw4w9WgXcQ", "other-url"),
        ("https://youtube.com/watch?v=dQw4w9WgXcQ", "other-url"),
        ("https://m.youtube.com/watch?v=dQw4w9WgXcQ", "other-url"),
        ("https://music.youtube.com/watch?v=dQw4w9WgXcQ", "other-url"),
        ("https://open.spotify.com/track/3Vr5jdQHibI2q0A0KW4RWk", "spotify"),
        ("https://open.spotify.com/album/1XkGORuUX2QGOEIL4EbJKm?si=abc", "spotify"),
        ("https://open.spotify.com/intl-de/playlist/37i9dQZF1DXcBWIGoYBM5M", "spotify"),
        ("https://play.spotify.com/track/3Vr5jdQHibI2q0A0KW4RWk", "spotify"),
        ("https://spotify.link/abc123", "spotify"),
        ("spotify:track:3Vr5jdQHibI2q0A0KW4RWk", "spotify"),
        ("https://not-spotify.com/track/123", "other-url"),
        ("https://open.spotify.com.evil.example/track/123", "other-url"),
        ("https://soundcloud.com/artist/song", "other-url"),
        ("http://127.0.0.1:8080/x", "other-url"),
        // Used to be `file.unwrap()` on `None`.
        ("https://cdn.discordapp.com/attachments/1/2/a.mp3", "other-url"),
    ] {
        assert_eq!(kind(input), expected, "{input:?}");
    }
}

#[test]
fn the_raw_link_and_the_canonical_playlist_are_both_kept() {
    let raw = "https://www.youtube.com/watch?v=abc&list=PL0123456789";
    let Request::Youtube { raw: kept, link } = classify(raw, None) else { panic!("youtube") };
    assert_eq!(kept, raw);
    assert_eq!(
        link,
        YoutubeLink::Playlist { canonical: "https://www.youtube.com/playlist?list=PL0123456789".into() }
    );
}

#[test]
fn a_discord_file_link_with_its_file_is_an_attachment() {
    // Build the `Attachment` by deserializing a minimal JSON literal.
    let file = attachment("https://cdn.discordapp.com/attachments/1/2/a.mp3");
    assert!(matches!(
        classify("https://cdn.discordapp.com/attachments/1/2/a.mp3", Some(file.clone())),
        Request::Attachment(_)
    ));
    // The file only counts for its own host.
    assert!(matches!(classify("bohemian rhapsody", Some(file)), Request::Search(_)));
}

const LIMITS: Limits = Limits { playlist: 300 };

#[tokio::test]
async fn what_needs_no_lookup_resolves_without_one() {
    let query = |r: ResolvedQuery| { assert!(r.shortfall.is_none()); r.query.0 };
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
    let bad = resolve(classify("https://www.youtube.com/playlist?list=--batch-file", None), LIMITS).await;
    assert_eq!(bad.unwrap_err().to_string(), CrackedError::InvalidPlaylist.to_string());
    for url in [
        "http://127.0.0.1:8080/x",
        "http://192.168.1.1/a.mp3",
        "http://169.254.169.254/latest/meta-data/",
        "https://cdn.discordapp.com.evil.example@10.0.0.1/a.mp3",
    ] {
        let refused = resolve(classify(url, None), LIMITS).await;
        assert_eq!(refused.unwrap_err().to_string(), CrackedError::UrlNotAllowed.to_string(), "{url}");
    }
}
```

- [ ] **Step 2: Run** `cargo nextest run -p crack-music intake` — expect a compile failure.

- [ ] **Step 3: Implement `intake.rs`** as the rules and the table above say. The Spotify hosts are a private `const SPOTIFY_HOSTS: [&str; 3]` here.

- [ ] **Step 4: Move `/play` onto it.** `query_type_from_url` keeps its signature and becomes: the `guild_id` check; `classify(url, file)`; `resolve(request, Limits { playlist: ctx.data().bot_settings.get_playlist_limit() }).await?`; the guild-settings fetch (`NoGuildSettings`); `check_banned_domains(&guild_settings, Some(resolved.query))?`; `Ok(query.map(|query| ResolvedQuery { query, shortfall: resolved.shortfall }))`. Delete the imports it no longer uses.

- [ ] **Step 5: Run** `cargo nextest run -p crack-music -p crack-core` (the six live-YouTube tests in `crack-music` stay ignored as they are today; DB-backed tests need the local `pg` container, say which were skipped if it is not up) and `cargo clippy --workspace --all-targets` (no new warnings).

- [ ] **Step 6: Commit** — `refactor(music): one classify and one resolve for what /play is given`

---

### Task 2: `resolve_one`, and `/gp submit` moved onto the same classifier

**Files:**
- Modify: `crack-music/src/intake.rs`
- Modify: `crack-core/src/commands/music/gp/commands.rs` (`gp_spotify_query` at ~543, `gp_submit` at ~597, imports)
- Modify: `crack-types/src/lib.rs` (delete `SPOTIFY_HOSTS`, `is_spotify_url`, `impl FromStr for QueryType`, and the three tests `spotify_urls_are_recognised`, `non_spotify_urls_are_not_claimed`, `bare_words_are_still_keywords`, whose cases Task 1's table already holds)

**Interfaces:**
- Consumes: Task 1's `Request`, `classify`; `crate::sources::sleevenote::resolve_spotify`; `SPOTIFY_GP_ONE_SONG`, `SPOTIFY_NOTHING_PLAYABLE`.
- Produces:

```rust
impl Request {
    /// Whether resolving this takes an HTTP round trip slow enough that a
    /// command should defer its reply first.
    pub fn needs_lookup(&self) -> bool      // true for Spotify only
}
/// Resolve a request that must be exactly one song (the game's rule).
pub async fn resolve_one(request: Request) -> CrackedResult<QueryType>
```

| Request | `resolve_one` |
|---|---|
| `Search(s)` | `Keywords(s)` |
| `Youtube { raw, .. }` (any `link`) | `VideoLink(raw)` |
| `OtherUrl(raw)` | `VideoLink(raw)` |
| `Spotify(raw)` | the body of today's `gp_spotify_query`, comment included |
| `Attachment(file)` | `File(file)` |

- [ ] **Step 1: Write the failing tests** in `intake.rs` `mod tests`:

```rust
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
    assert!(classify("https://open.spotify.com/track/3Vr5jdQHibI2q0A0KW4RWk", None).needs_lookup());
    assert!(classify("spotify:album:1XkGORuUX2QGOEIL4EbJKm", None).needs_lookup());
    for input in ["bohemian rhapsody", "https://www.youtube.com/watch?v=x", "https://soundcloud.com/a/b"] {
        assert!(!classify(input, None).needs_lookup(), "{input}");
    }
}
```

- [ ] **Step 2: Run** `cargo nextest run -p crack-music intake` — expect a compile failure.

- [ ] **Step 3: Implement** `needs_lookup` and `resolve_one`.

- [ ] **Step 4: Move `/gp submit` onto it.** In `gp_submit`, the `match QueryType::from_str(query)…` block becomes: `let request = classify(query, None);` then `if request.needs_lookup() { ctx.defer_ephemeral().await?; }` (keep the comment explaining why only this path defers up front) then `let query_type = resolve_one(request).await?;`. Delete `gp_spotify_query`. Then delete the crack-types items listed under Files.

- [ ] **Step 5: Run** `cargo nextest run -p crack-types -p crack-music -p crack-core` and `cargo clippy --workspace --all-targets`. `grep -rn 'is_spotify_url\|QueryType::from_str\|gp_spotify_query' --include=*.rs crack-*/` prints nothing.

- [ ] **Step 6: Commit** — `refactor(gp): /gp submit classifies its input the way /play does`

---

### Task 3: `QueryType` holds only what can be played

**Files:**
- Modify: `crack-types/src/lib.rs` (the enum, its arrow diagram, `build_query_base`)
- Modify: `crack-music/src/music/query.rs`, `crack-core/src/music/query_modes.rs`, `crack-core/src/music/queue_logged.rs`, `crack-core/src/music/mod.rs`, `crack-testing/src/lib.rs`, and any other site the compiler reports

**Interfaces:**
- Produces: `QueryType` with exactly `Keywords`, `KeywordList`, `VideoLink`, `PlaylistLink`, `File`, `NewYoutubeDl`, `YoutubeSearch`, `None`. Later tasks add nothing to it.

- [ ] **Step 1: Delete** `QueryType::SpotifyLink` and `QueryType::SpotifyTracks`, then every match arm on either that the compiler reports (38 sites at the time of writing: `grep -rn 'SpotifyLink\|SpotifyTracks' --include=*.rs crack-*/`). Also delete: `unresolved_spotify_link` and its re-export in `crack-core/src/music/mod.rs`; `impl From<Vec<SpotifyTrack>> for Queries`; the `source_of(&QueryType::SpotifyTracks(vec![]))` assertion in `queue_logged.rs` tests; imports left unused. Rewrite the doc comment above `source_of` and the diagram above the enum so neither mentions a variant that is gone. Where an arm is the only thing a `match` distinguishes, keep the `match`; do not restructure the function.

- [ ] **Step 2: Run** `cargo clippy --workspace --all-targets` (no new warnings: this is the check that every site was found) and `cargo nextest run -p crack-types -p crack-testing -p crack-music -p crack-core`. `grep -rn 'SpotifyLink\|SpotifyTracks\|unresolved_spotify_link' --include=*.rs crack-*/` prints nothing. `crack-music/src/sources/spotify.rs` still exists.

- [ ] **Step 3: Commit** — `refactor(types): QueryType drops the two variants that were never playable`

---

### Task 4: The Lyra link parser

**Files:**
- Create: `crack-music/src/sources/lyra.rs`
- Modify: `crack-music/src/sources/mod.rs` (`pub mod lyra;`)

**Interfaces:**
- Consumes: nothing from earlier tasks.
- Produces:

```rust
pub const LYRA_HOST: &str = "listen.lyramusic.app";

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

- [ ] **Step 3: Implement `parse_lyra_url`.** `url::Url::parse`, the host must equal `LYRA_HOST` (`Url` lower-cases it), then exactly two non-empty path segments (a trailing slash is not a segment). The id segment must be 1–64 characters of ASCII alphanumerics. The origin is read from `query_pairs()`.

- [ ] **Step 4: Run** `cargo nextest run -p crack-music lyra` — pass. Clippy on `crack-music`.

- [ ] **Step 5: Commit** — `feat(music): parse Lyra Music links`

---

### Task 5: Reading Lyra's link-preview page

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

### Task 6: A Deezer album or playlist as searches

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

### Task 7: Resolve a Lyra link, and add it to the intake

**Files:**
- Modify: `crack-common/src/messages.rs`, `crack-common/src/errors.rs` (variant, `Display`, the manual `PartialEq`, any other match the compiler reports)
- Modify: `crack-music/src/sources/lyra.rs` (resolver), `crack-music/src/music/query.rs` (`lyra_query`, next to `spotify_query`)
- Modify: `crack-music/src/intake.rs` (`Request::Lyra` and its four arms)

**Interfaces:**
- Consumes: everything Tasks 1–6 produce; `crate::music::query::{spotify_query, ListingShortfall}`; `crack_common::format::{escape, clip}`.
- Produces:

```rust
// crack-common/src/messages.rs
pub const LYRA_LOOKUP_FAILED: &str = "⚠️ **I couldn't read that Lyra link.**\nSearch for the track by name and I'll play it.";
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

// crack-music/src/intake.rs
Request::Lyra(String)       // a link whose host is exactly lyra::LYRA_HOST, unparsed
```

`resolve_lyra`, by what `parse_lyra_url` returns:

| Parsed | Result |
|---|---|
| `None` | `Err(Other(LYRA_UNSUPPORTED_KIND))`, no request |
| `Track` | `fetch_preview("track", code)`; `song_query` → `Song(q)`; a fetch failure, no preview, a preview that is not `Song`, or a blank title → `Err(Other(LYRA_LOOKUP_FAILED))` with one `tracing::warn!` naming the URL and the reason |
| `Listing`, `Deezer(id)` | `deezer::listing_queries(kind, id, limit)` → `Listing(queries)`; `Api { code: 800, .. }` → `Err(Other(LYRA_NOTHING_PLAYABLE))`; any other failure → `Err(Other(LYRA_LOOKUP_FAILED))` + WARN |
| `Listing`, `Spotify(id)` | `Spotify(spotify_url(kind, &id))`, no request here |
| `Listing`, no origin | `fetch_preview(kind.segment(), id)`, any failure treated as no preview; `Err(unreadable_listing(preview))` |

`song_query`: `"{title} {description}"` when the description is present, the title alone otherwise; `None` unless `kind == Song`. `unreadable_listing`: with a preview, `LyraListingUnreadable { name: escape(&clip(title, 100)), detail: escape(&clip(description or "", 40)) }` (clip first, so the cut can never land between an escaping backslash and the character it escapes); without one, `Other(LYRA_LISTING_UNREADABLE)`.

`lyra_query`: `Song(q)` → `Keywords(q)`; `Listing` of one → `Keywords`; of several → `KeywordList`; empty → `Err(Other(LYRA_NOTHING_PLAYABLE))`; `Spotify(url)` → `spotify_query(&url).await`. Shortfall is `None` except on the Spotify branch. Log one `info!` line with the kind and count, as `spotify_query` does.

The four intake arms:

| Function | `Request::Lyra(raw)` |
|---|---|
| `classify` | a new rule between rules 3 and 4: host `lyra::LYRA_HOST` → `Lyra(input)` |
| `resolve` | `lyra_query(&raw, limits.playlist)`, shortfall passed through |
| `resolve_one` | `parse_lyra_url(&raw)` first: `Listing` → `Err(Other(LYRA_GP_ONE_SONG))` and `None` → `Err(Other(LYRA_UNSUPPORTED_KIND))`, both before any request; `Track` → `lyra_query(&raw, 1)` and return its query |
| `needs_lookup` | `true` |

Nothing in crack-core changes: `/play`, `/get_metadata` and `/gp submit` already go through these functions.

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
        resolve_lyra("https://listen.lyramusic.app/artist/abc", 300).await.unwrap_err().to_string(),
        LYRA_UNSUPPORTED_KIND
    );
    assert_eq!(
        resolve_lyra("https://listen.lyramusic.app/playlist/abc?providerType=spotify&providerId=37i9dQZF1DXcBWIGoYBM5M", 300).await.unwrap(),
        LyraResolution::Spotify("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M".into())
    );
}
```

In `intake.rs` `mod tests`: add `Request::Lyra(_) => "lyra"` to `kind`, and

```rust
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
        assert_eq!(resolve_one(request).await.unwrap_err().to_string(), LYRA_GP_ONE_SONG, "{url}");
    }
    let err = resolve_one(classify("https://listen.lyramusic.app/user/abc", None)).await.unwrap_err();
    assert_eq!(err.to_string(), LYRA_UNSUPPORTED_KIND);
}

#[tokio::test]
async fn a_lyra_link_that_cannot_be_played_is_refused_by_resolve_too() {
    let err = resolve(classify("https://listen.lyramusic.app/radio/abc", None), LIMITS).await.unwrap_err();
    assert_eq!(err.to_string(), LYRA_UNSUPPORTED_KIND);
}
```

- [ ] **Step 2: Run** `cargo nextest run -p crack-music lyra intake` — expect a compile failure.

- [ ] **Step 3: Implement** the strings, the error variant, the resolver and `lyra_query` as the first table says.

- [ ] **Step 4: Add `Request::Lyra`** and the four arms in the second table. The compiler names every match that needs one.

- [ ] **Step 5: Run** `cargo nextest run -p crack-common -p crack-music -p crack-core` — pass; `cargo clippy --workspace --all-targets` — no new warnings. `git diff --stat master -- crack-core/` shows no file touched by this task's commit.

- [ ] **Step 6: Check it against the real thing, once, by hand** (not a test; say in the task report what each printed). With a scratch `#[ignore]`d test you delete afterwards, call `resolve(classify(url, None), Limits { playlist: 300 })` on:
  - `https://listen.lyramusic.app/track/6526b1OpKSQUsQSkqRlgUg` → `Keywords("More Than a Feeling Boston")`
  - `https://listen.lyramusic.app/album/b2f89df4d5af5d4bfa66ae566bc1c2da?providerType=deezer&providerId=8497029` → `KeywordList` of 8, first `"More Than a Feeling Boston"`
  - `https://listen.lyramusic.app/playlist/43fXy9w9PuTpNEVwnwNrYB` → the named "can't read the songs in Men Among The Ruins (15 tracks)" error

  One request each. Nothing from this step is committed.

- [ ] **Step 7: Commit** — `feat: play Lyra Music links in /play and /gp submit`

---

### Task 8: Changelog, version, full gate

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

### Fixed

- A `cdn.discordapp.com` link typed into `/play` without attaching the file no
  longer crashes the command; it is tried as an ordinary link.

### Changed

- Internal: every command that takes a song now decides what it was given in
  one place (`crack-music`'s `intake` module), so a new link source is added
  once instead of once per command.
```

- [ ] **Step 2: Bump** `0.48.0` → `0.49.0` in the same files as `b31782a0`; `python3 scripts/check_changelog.py` passes.

- [ ] **Step 3: Full gate** — `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets` (no new warnings); `cargo nextest run --workspace` (plus the `db-tests` features if the local `pg` container is up; if it is not, run the non-DB subset and say which were skipped). `grep -rn 'api.lyramusic.app\|proxy/api' --include=*.rs crack-*/` prints nothing.

- [ ] **Step 4: Commit** — `v0.49.0: Lyra Music links`
