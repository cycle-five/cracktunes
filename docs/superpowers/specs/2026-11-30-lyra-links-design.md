# Lyra Music links — design

Date: 2026-11-30. Size: a small change (one new source module, one new query
variant, a handful of strings). Ships as a minor version.

## Intent

People in the servers use Lyra Music (`listen.lyramusic.app`), a free
Spotify-like player that imports playlists from other services. When one of
them pastes a Lyra link into `/play`, it fails: the link falls through to
yt-dlp (`crack-core/src/music/query_modes.rs`, the `Some(other)` branch), and
the Lyra page is an empty app shell with nothing to extract.

The bot should play what a Lyra link points at whenever Lyra makes that
knowable, and say plainly what to do when it does not.

## What Lyra exposes (measured 2026-11-30)

| Link | Example | What can be read |
|---|---|---|
| Track share link | `/track/6526b1OpKSQUsQSkqRlgUg` | Preview page: `og:title` "More Than a Feeling", `og:description` "Boston", `og:type` `music.song` |
| Album, address-bar form | `/album/<32 hex>?providerType=deezer&providerId=8497029` | No preview page (404). The query string names the source; Deezer's public API returns the album (Boston, 8 tracks) |
| Playlist share link | `/playlist/43fXy9w9PuTpNEVwnwNrYB` | Preview page: name "Men Among The Ruins", `og:description` "15 tracks", `og:type` `music.playlist`. **No songs, no source id** |

Facts the design rests on:

- Share codes are 22 characters of `[0-9A-Za-z]`. They look like Spotify ids
  and are not: Spotify does not know them, and Lyra returns 404 for real
  Spotify ids.
- The preview page is served only to a fixed list of link-preview crawlers,
  matched on the User-Agent. `… (like Discordbot)` is accepted; a browser or a
  generic bot name gets the empty shell.
- Lyra's own API signs every request (`X-Sig`, `X-Nonce`, `X-Cert`). It is not
  open to us.
- The app's link kinds are `track`, `album`, `artist`, `playlist`, `podcast`,
  `radio`, `user`, plus `jam`.

## Goals

- A Lyra track link plays the song, in `/play` and in `/gp submit`.
- A Lyra album or playlist link that names a Deezer or Spotify source queues
  that listing.
- Every other Lyra link gets a specific, useful reply instead of a yt-dlp
  error. A Lyra URL never reaches yt-dlp.

## Non-goals

- Reading the songs of a shared Lyra playlist or a playlist made inside Lyra.
- Artist, user, radio, podcast and jam links.
- A `providerType` of `youtube` or anything else not listed above. None has
  been seen in a link; add one when a real link shows its shape.

## Anti-goals

- Calling Lyra's signed API, or reproducing its signature.
- Guessing a playlist from its name or cover art.
- Claiming to be Discord's crawler outright. The User-Agent names the bot and
  says `like Discordbot`.

## Approaches

1. **Tracks only**, from the preview page. Smallest; leaves albums failing
   with the same yt-dlp error as today.
2. **Tracks from the preview page, listings from the source named in the
   URL.** Chosen. Uses only a public page and Deezer's public, documented API,
   and reuses the Spotify path for Spotify-sourced listings.
3. **Everything through Lyra's API.** Would have covered shared playlists.
   Ruled out when the API turned out to require a signed request.

Shared playlists are the case people most want, and option 2 does not cover
them. Nothing public does. The reply for that case tells the user what works
instead.

## Design

### Classifying the link

- `crack-types`: `is_lyra_url(s)`, an exact host match on
  `listen.lyramusic.app`, next to `is_spotify_url`. `QueryType::from_str`
  checks it before the generic URL case and returns a new
  `QueryType::LyraLink(String)`.
- `LyraLink` mirrors `SpotifyLink`: a promise that an entry point resolves it
  before anything plays it. Every existing match that errors on an unresolved
  `SpotifyLink` gets the equivalent arm. (My call: a variant rather than a
  host check at each entry point, so the compiler finds every site and a Lyra
  URL cannot become a `VideoLink`.)
- `query_type_from_url` gets a `Some("listen.lyramusic.app")` arm ahead of the
  yt-dlp fallback.

### `crack-music/src/sources/lyra.rs`

A pure parser and an async resolver, shaped like `sources/sleevenote.rs`.

```rust
pub enum LyraLink {
    Track { code: String },
    Listing { kind: ListingKind, origin: Option<Origin> }, // album | playlist
    Unsupported { kind: String },                          // artist, user, radio, podcast, jam
}
pub enum Origin { Deezer(u64), Spotify(String) }
```

- `parse_lyra_url(&str) -> Option<LyraLink>`: no I/O. `origin` comes from
  `providerType` + `providerId`. A Deezer id must parse as `u64`; a Spotify id
  must be 22 characters of `[0-9A-Za-z]`. Anything else is `origin: None`.
  Raw query-string values are never interpolated into a URL.
- **Track** → GET the link with the crawler User-Agent, read `og:title`,
  `og:description` and `og:type`. `music.song` with a title becomes
  `QueryType::Keywords("{title} {artist}")`, title first, as the Spotify path
  orders it. HTML entities are decoded (`scraper` is already in the lockfile;
  confirm it is reachable from crack-music or add it).
- **Listing with `Origin::Deezer`** → `https://api.deezer.com/{album|playlist}/{id}`,
  deserialized into typed serde structs (no `serde_json::Value`). Deezer
  answers errors with HTTP 200 and an `error` object; model that as a variant.
  Tracks become a `KeywordList`, capped by the existing playlist limit, paging
  through `…/tracks?index=` when the listing is longer than the first page.
- **Listing with `Origin::Spotify`** → build
  `https://open.spotify.com/{album|playlist}/{id}` from the validated id and
  hand it to the existing `spotify_query`, shortfall included. Not yet seen in
  a real Lyra link; covered by a unit test on the URL it builds.
- **Listing with no origin** → fetch the preview for the name and track count
  when it is there, and return an error carrying them.
- **Unsupported** → an error naming the kind.

One song is `Keywords`, several are `KeywordList`, for the same reason as in
`spotify_query`: the reply is built from the query type.

### Requests

- Fixed hosts only: `listen.lyramusic.app` and `api.deezer.com`. Redirects are
  not followed off those hosts.
- A short timeout (5 s each). `/gp submit` already defers when a lookup is
  slow; it defers up front for a Lyra link as it does for Spotify.
- User-Agent: `Mozilla/5.0 (compatible; cracktunes/<version>; like Discordbot)`.

### What the user sees

Strings live in `crack-common/src/messages.rs`. Wording is the builder's to
polish; the content is:

- Shared playlist or album with no source:
  "I can't read the songs in **Men Among The Ruins** (15 tracks) — Lyra
  doesn't share them. If it came from Spotify, paste the Spotify link
  instead." Falls back to a nameless version when the preview is missing.
- Unsupported kind: "I can't play that kind of Lyra link. Track links work."
- Preview unreadable (Lyra changed its crawler list, or is down): "I couldn't
  read that Lyra link." Logged at WARN with the reason, since this is the
  failure that means the integration needs attention.
- `/gp submit` with a listing: the existing one-song refusal, reworded so it
  does not say "Open it on Spotify".

### Metrics

No new `Source` label. A resolved Lyra link is searched and played on YouTube
and counts there, as a pasted Spotify link does. An unresolved `LyraLink`
that reaches a queue call counts as `Other`.

### Tests

No live network, per the repo's CI rule. Parser cases for every row of the
table plus malformed ids; the three captured preview pages and a Deezer album
response as fixtures; the Deezer error body; `from_str` returning `LyraLink`;
a Lyra-looking host that is not Lyra (`listen.lyramusic.app.evil.example`)
staying out.

## Left to the builder

- The HTML extraction (scraper vs a small regex) and where the fixtures live.
- Whether the Deezer structs belong in `lyra.rs` or a sibling `deezer.rs`.
- Final wording of the strings.

## Known fragility

The track path depends on Lyra keeping the preview page and its crawler list.
When either changes, tracks fail with the "couldn't read" reply and a WARN
line; nothing else in the bot is affected.
