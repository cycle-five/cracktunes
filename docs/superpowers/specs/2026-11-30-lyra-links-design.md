# Query intake, and Lyra Music links — design

Date: 2026-11-30. Two parts on one branch, shipped as v0.49.0: a refactor that
gives "what did the user ask for, and how does it become playable" one owner,
and Lyra Music as the first source added through it.

## Intent

People in the servers use Lyra Music (`listen.lyramusic.app`), a free
Spotify-like player that imports playlists from other services. A Lyra link
pasted into `/play` fails today: it falls through to yt-dlp, and the Lyra page
is an empty app shell with nothing to extract.

Adding Lyra the way Spotify was added showed that there is no place to add a
source. The owner's call (2026-11-30): fix that seam now and add Lyra through
it, rather than copy the Spotify pattern a second time.

## Part 1 — the intake seam

### What is wrong today

`QueryType` (crack-types) means two things at once: what the user asked for
(`SpotifyLink`, `VideoLink`, `Keywords`) and what the player can run
(`NewYoutubeDl`, `KeywordList`). The step between them has no owner:

- **Two classifiers that disagree.** `QueryType::from_str` (crack-types) is
  used only by `/gp submit`. `query_type_from_url` (crack-core) is used by
  `/play` and `/get_metadata`, re-parses hosts itself, and needs a poise
  `Context`, so none of it can be unit-tested. The two accept different links
  only because they are different code.
- **Runtime policing.** `SpotifyLink` is documented as "a promise that nothing
  below the entry point observes this variant", enforced by nine
  `unresolved_spotify_link` error arms across crack-music and crack-core.
- **A dead variant.** `QueryType::SpotifyTracks` has not been constructed
  outside a test since the rspotify path died, and still has thirteen live
  match arms.
- **A panic.** A `cdn.discordapp.com` link typed into `/play` or
  `/get_metadata` with no attachment hits `file.unwrap()`.

### Goals

- One pure function decides what an input is. One async function turns it
  into something playable. Both are plain functions in crack-music, testable
  without Discord.
- `QueryType` holds only what can be played. "Unresolved link" stops being a
  runtime error and becomes unrepresentable.
- Adding a source is: one module with a parser and a resolver, one enum
  variant, and the match arms the compiler asks for, all in one file.
- No behaviour change in Part 1, with the two exceptions listed below.

### Non-goals

- Renaming `QueryType`, removing the `NewQueryType` wrapper, or touching the
  `mode_*` queueing methods beyond deleting arms.
- Making `/gp submit` accept what `/play` accepts. It keeps its own narrower
  rule; the rule just moves next to the other one.
- The metrics host table in `crack-metrics` (`Source::from_host`). It answers
  a different question (where audio was fetched from, including SoundCloud and
  `youtu.be`) and stays as it is.
- Deleting `sources/spotify.rs` or `SpotifyTrack`. Orphan modules are on the
  owner's hold list.
- `check_banned_domains`, a stub that returns its input. Left in place.

### Approaches

1. **Two types and two functions.** Chosen by the owner. A closed `Request`
   enum for what was asked, `classify` and `resolve` over it; `QueryType`
   loses its two asked-for variants. Exhaustive matches mean the compiler
   lists what a new source must fill in.
2. **A `LinkSource` trait with a registry.** The literal "general interface".
   Trades exhaustiveness for dynamic dispatch, and per-command rules ("`/gp`
   takes one song") become trait methods. Too much machinery for four sources.
3. **Tidy in place.** Share a host list and a helper. Leaves the two-jobs
   enum and the runtime arms.

### Design

A new module `crack-music/src/intake.rs`.

```rust
/// What the user asked for.
pub enum Request {
    Search(String),                              // not a link
    Youtube { raw: String, link: YoutubeLink },  // host www.youtube.com
    Spotify(String),                             // a Spotify URL or spotify: URI, unparsed
    Attachment(Attachment),                      // an uploaded file
    OtherUrl(String),                            // any other link with a host
}
pub enum YoutubeLink { Playlist { canonical: String }, BadPlaylist, Video }

pub fn classify(input: &str, attachment: Option<Attachment>) -> Request;   // pure, total
pub async fn resolve(request: Request, limits: Limits) -> Result<ResolvedQuery, Error>;
pub async fn resolve_one(request: Request) -> CrackedResult<QueryType>;
impl Request { pub fn needs_lookup(&self) -> bool }
pub struct Limits { pub playlist: u64 }
```

- `classify` reproduces `query_type_from_url`'s branching exactly, including
  its oddities: only `www.youtube.com` is special-cased (`youtu.be`,
  `music.youtube.com`, `m.youtube.com` and bare `youtube.com` are `OtherUrl`
  and go to yt-dlp, as today); a string that parses as a URL with no host
  (`artist: song`) is a `Search`; `spotify:` URIs are `Spotify`.
- `resolve` is what `/play` and `/get_metadata` need: `Search` → `Keywords`;
  `Youtube` → `PlaylistLink` / `InvalidPlaylist` error / `VideoLink`;
  `Spotify` → `spotify_query`; `Attachment` → `File`; `OtherUrl` → the
  public-address check, then yt-dlp metadata → `NewYoutubeDl`.
- `resolve_one` is what `/gp submit` needs: exactly one song, never a queue.
  `Search` → `Keywords`; `Youtube` and `OtherUrl` → `VideoLink(raw)` (as
  `from_str` did); `Spotify` → one track, or the one-song refusal for an album
  or playlist. `needs_lookup` says whether the command should defer first.
- `query_type_from_url` keeps its signature and shrinks to: guild check,
  `classify`, `resolve`, guild-settings fetch, the banned-domains stub.
- `gp_submit` becomes `classify` + defer-if-`needs_lookup` + `resolve_one`.
  `gp_spotify_query` moves into `resolve_one`.
- Removed: `QueryType::SpotifyLink`, `QueryType::SpotifyTracks`, every arm on
  either, `unresolved_spotify_link`, `impl FromStr for QueryType`,
  `is_spotify_url`, `SPOTIFY_HOSTS` in crack-types,
  `impl From<Vec<SpotifyTrack>> for Queries`.

### The two behaviour changes in Part 1

1. A `cdn.discordapp.com` link with no attachment is an `OtherUrl` instead of
   a panic.
2. In `/gp submit`, a string that starts with `http://` or `https://` but is
   not a parseable URL (for example `https://` followed by words with spaces)
   becomes a search instead of a link that could only fail.

## Part 2 — Lyra Music links

### What Lyra exposes (measured 2026-11-30)

| Link | Example | What can be read |
|---|---|---|
| Track share link | `/track/6526b1OpKSQUsQSkqRlgUg` | Preview page: `og:title` "More Than a Feeling", `og:description` "Boston", `og:type` `music.song` |
| Album, address-bar form | `/album/<32 hex>?providerType=deezer&providerId=8497029` | No preview page (404). The query string names the source; Deezer's public API returns the album (Boston, 8 tracks) |
| Playlist share link | `/playlist/43fXy9w9PuTpNEVwnwNrYB` | Preview page: name "Men Among The Ruins", `og:description` "15 tracks", `og:type` `music.playlist`. **No songs, no source id** |

- Share codes are 22 characters of `[0-9A-Za-z]`. They look like Spotify ids
  and are not.
- The preview page is served only to a fixed list of link-preview crawlers,
  matched on the User-Agent. `… (like Discordbot)` is accepted; a browser or a
  generic bot name gets the empty shell.
- Lyra's own API signs every request (`X-Sig`, `X-Nonce`, `X-Cert`). It is not
  open to us.
- The app's link kinds are `track`, `album`, `artist`, `playlist`, `podcast`,
  `radio`, `user`, plus `jam`.

### Goals

- A Lyra track link plays the song, in `/play` and in `/gp submit`.
- A Lyra album or playlist link that names a Deezer or Spotify source queues
  that listing.
- Every other Lyra link gets a specific, useful reply. A Lyra URL never
  reaches yt-dlp.

### Non-goals

- Reading the songs of a shared Lyra playlist or a playlist made inside Lyra.
- Artist, user, radio, podcast and jam links.
- A `providerType` of `youtube` or anything else not seen in a real link.

### Anti-goals

- Calling Lyra's signed API, or reproducing its signature.
- Guessing a playlist from its name or cover art.
- Claiming to be Discord's crawler outright. The User-Agent names the bot and
  says `like Discordbot`.

### Approaches

1. **Tracks only**, from the preview page. Leaves albums failing.
2. **Tracks from the preview page, listings from the source named in the
   URL.** Chosen. Public page plus Deezer's public, documented API, and the
   existing Spotify path for Spotify-sourced listings.
3. **Everything through Lyra's API.** Ruled out: the API requires a signed
   request.

Shared playlists are what people most want, and nothing public covers them.
The reply for that case says what works instead.

### Design

Lyra is one more `Request` variant: `Request::Lyra(String)`, classified by an
exact host match on `listen.lyramusic.app`, with arms in `resolve`,
`resolve_one` and `needs_lookup`.

`crack-music/src/sources/lyra.rs` holds a pure parser and an async resolver:

```rust
pub enum LyraLink {
    Track { code: String },
    Listing { kind: ListingKind, id: String, origin: Option<Origin> },  // album | playlist
}
pub enum Origin { Deezer(u64), Spotify(String) }
pub fn parse_lyra_url(&str) -> Option<LyraLink>;   // None: a kind that cannot be played
```

- `origin` comes from `providerType` + `providerId`. A Deezer id must parse as
  `u64`; a Spotify id must be 22 characters of `[0-9A-Za-z]`. Anything else is
  no origin. Raw query-string values are never interpolated into a URL.
- **Track** → GET `https://listen.lyramusic.app/track/{code}` with the crawler
  User-Agent, read `og:title`, `og:description`, `og:type`. `music.song` with
  a title becomes a search for `"{title} {artist}"`, title first, as the
  Spotify path orders it.
- **Listing, Deezer origin** → `sources/deezer.rs` reads
  `https://api.deezer.com/{album|playlist}/{id}/tracks`, paging by an index we
  compute, into typed serde structs. Deezer reports errors as HTTP 200 with an
  `error` object. Capped by the configured playlist limit.
- **Listing, Spotify origin** → build `https://open.spotify.com/{kind}/{id}`
  from the validated id and hand it to `spotify_query`. Not yet seen in a real
  Lyra link.
- **Listing, no origin** → fetch the preview for the name and count when it is
  there, and return an error carrying them.
- **`None`** → the "can't play that kind of Lyra link" error.
- In `resolve_one` (the game), a listing is refused before any request.

### Requests

- Fixed hosts only: `listen.lyramusic.app` and `api.deezer.com`. Every URL is
  built from validated parts. Redirects are not followed.
- 5 s timeout per request; response bodies are size-capped.
- User-Agent: `Mozilla/5.0 (compatible; cracktunes/<version>; like Discordbot)`.

### What the user sees

Strings live in `crack-common/src/messages.rs`.

- Shared playlist or album with no source: "I can't read the songs in **Men
  Among The Ruins** (15 tracks) — Lyra doesn't share them. If it came from
  Spotify, paste the Spotify link instead." A nameless version when the
  preview is missing. The name comes from Lyra, so it is escaped and clipped.
- A kind that cannot be played: "I can't play that kind of Lyra link. Track
  links work."
- Preview unreadable (Lyra changed its crawler list, or is down): "I couldn't
  read that Lyra link." Logged at WARN with the reason.
- `/gp submit` with a listing: a one-song refusal worded for Lyra.

### Metrics

No new `Source` label. A resolved Lyra link is searched and played on YouTube
and counts there, as a pasted Spotify link does.

## Tests

No live network, per the repo's CI rule.

- Part 1: a table of inputs pinning `classify` to today's behaviour, oddities
  included; the branches of `resolve` and `resolve_one` that need no network.
- Part 2: parser cases for every row of the Lyra table plus malformed ids;
  the captured preview pages and a Deezer page as fixtures; Deezer's error
  body; paging that cannot loop forever; a hostile playlist name.

## Known fragility

The Lyra track path depends on Lyra keeping the preview page and its crawler
list. When either changes, tracks fail with the "couldn't read" reply and a
WARN line; nothing else in the bot is affected.
