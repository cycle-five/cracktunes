//! Looking a query up: a query in, a playable link and its metadata out.
//!
//! [`Backend`] is the one seam every `/play` lookup goes through. It takes
//! plain data and knows nothing of Discord: no command context, no reply. What
//! the user must be told (the Lavalink rescue notice) is reported in
//! [`Found::via`] and said by the caller. [`LocalBackend`] is the lookup chain
//! the bot runs in-process.

use crate::http_utils;
use crate::music::{
    lavalink::{self, find, node::NodeApi, rescue::rescue, Route},
    pace::Pace,
    player::{PlayLink, PlaySource},
    queue::{new_track, QueuedTrack},
    songbird_player::warm_input,
};
use crate::{
    db::track_match::{promptly, Cached, TrackMatch},
    sources::proxy_fallback::with_proxy_fallback,
};
use crack_common::errors::{CrackedError, Error};
use crack_metrics::{CacheOutcome, FailureReason, LookupStep, ResolveOutcome, Source, StepOutcome};
use crack_testing::{CrackTrackClient, Matched, ResolvedTrack, SongMatch};
use crack_types::{ytdl_for_url, Hint, QueryType};
use serenity::{all::UserId, async_trait};
use songbird::input::{AuxMetadata, Input, YoutubeDl};
use std::{future::Future, sync::Arc};

/// One query to look up. Who asked is the caller's business: the backend
/// neither receives nor echoes it.
#[derive(Debug, Clone)]
pub struct Lookup {
    pub query: QueryType,
    /// Nothing is playing and this track is what the queue waits for, so the
    /// time until it can be heard matters more than the time until its title
    /// is known.
    pub starts_now: bool,
}

/// How a track was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// A search picked the video for a song known by name: it may be the wrong
    /// one.
    Search(Matched),
    /// The user's own link or file.
    Link,
    /// The user's own link, which only the Lavalink node could read. The caller
    /// tells the user.
    Node,
}

/// What a lookup produced: how to play it and what is known about it. The
/// caller makes the queue entry and the play-log row from this and the
/// requester it holds.
#[derive(Debug)]
pub struct Found {
    pub source: PlaySource,
    /// `None` when the lookup produced no metadata:
    /// there is nothing to log, and the track still plays.
    pub metadata: Option<AuxMetadata>,
    pub via: Via,
}

impl Found {
    /// The track to queue, asked for by `requester` (`None`: autoplay).
    #[must_use]
    pub fn into_track(self, requester: Option<UserId>) -> QueuedTrack {
        let track = new_track(self.source, self.metadata, requester);
        match self.via {
            Via::Search(how) => track.matched(how),
            Via::Link | Via::Node => track,
        }
    }
}

/// Why a lookup gave no track.
#[derive(Debug)]
pub enum LookupError {
    /// Every step failed: the last one's error.
    Failed(CrackedError),
    /// The lookup ran out of time.
    TimedOut,
    /// The backend could not be asked at all; the text says why.
    Unavailable(String),
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(e) => e.fmt(f),
            Self::TimedOut => f.write_str(TIMED_OUT),
            Self::Unavailable(why) => write!(f, "{UNAVAILABLE}: {why}"),
        }
    }
}

impl std::error::Error for LookupError {}

/// What a user is told of a lookup that ran out of time.
const TIMED_OUT: &str = "The lookup timed out";
/// What a user is told of a backend that could not be asked.
const UNAVAILABLE: &str = "The lookup service is unavailable";

impl From<CrackedError> for LookupError {
    fn from(e: CrackedError) -> Self {
        Self::Failed(e)
    }
}

impl From<LookupError> for CrackedError {
    fn from(e: LookupError) -> Self {
        match e {
            LookupError::Failed(e) => e,
            LookupError::TimedOut => CrackedError::Other(TIMED_OUT),
            LookupError::Unavailable(why) => {
                // The user is told the fixed text; the reason is for the log.
                tracing::warn!("lookup backend unavailable: {why}");
                CrackedError::Other(UNAVAILABLE)
            },
        }
    }
}

/// Where a lookup is answered.
#[async_trait]
pub trait Backend: Send + Sync {
    /// # Errors
    /// [`LookupError::Failed`] when every step failed (the last one's error).
    async fn resolve(&self, lookup: Lookup) -> Result<Found, LookupError>;
}

/// Which source a query belongs to, for the playback metrics.
///
/// Every variant is named, so a new one forces a decision here. A pasted Spotify
/// link is turned into keyword searches before it gets this far, so it counts as
/// `Youtube`, which is where it is searched and played. `Spotify` is returned only
/// for a `VideoLink` / `NewYoutubeDl` URL whose host is Spotify's.
#[must_use]
pub fn source_of(query: &QueryType) -> Source {
    match query {
        QueryType::Keywords(_)
        | QueryType::Song(_)
        | QueryType::Songs(_)
        | QueryType::PlaylistLink(_) => Source::Youtube,
        QueryType::VideoLink(url) => source_of_url(url),
        QueryType::NewYoutubeDl((_, metadata)) => metadata
            .source_url
            .as_deref()
            .map_or(Source::Other, source_of_url),
        QueryType::File(_) => Source::File,
        QueryType::None => Source::Other,
    }
}

/// The source of a URL, by its host.
#[must_use]
pub fn source_of_url(url: &str) -> Source {
    match url::Url::parse(url) {
        Ok(parsed) => Source::from_host(parsed.host_str()),
        Err(_) => Source::Other,
    }
}

/// Record one resolve attempt: its outcome and wall time, and on `Err` the
/// bucketed reason.
pub fn note_resolve<T, E: std::fmt::Display>(
    source: Source,
    result: &Result<T, E>,
    elapsed: std::time::Duration,
) {
    match result {
        Ok(_) => crack_metrics::track_resolved(source, ResolveOutcome::Ok, elapsed),
        Err(e) => {
            crack_metrics::track_resolved(source, ResolveOutcome::Error, elapsed);
            crack_metrics::track_failed(source, FailureReason::classify(&e.to_string()));
        },
    }
}

/// Records a lookup step when dropped, so a step cut off by the lookup's time
/// limit or a cancel is recorded too.
struct StepTimer {
    step: LookupStep,
    began: tokio::time::Instant,
    outcome: StepOutcome,
}

impl Drop for StepTimer {
    fn drop(&mut self) {
        crack_metrics::lookup_step(self.step, self.outcome, self.began.elapsed());
    }
}

/// Run one lookup step and record its time and outcome under `step`: see
/// `cracktunes_lookup_step_duration_seconds` in docs/metrics.md.
async fn timed_step<T, E>(
    step: LookupStep,
    run: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let mut timer = StepTimer {
        step,
        began: tokio::time::Instant::now(),
        outcome: StepOutcome::CutOff,
    };
    let result = run.await;
    timer.outcome = if result.is_ok() {
        StepOutcome::Ok
    } else {
        StepOutcome::Error
    };
    result
}

/// What the local chain asks the outside world, behind a seam so a test
/// touches no network.
#[async_trait]
trait Steps: Send + Sync {
    /// The video for a song its source describes.
    async fn song(&self, song: &Hint) -> Result<SongMatch, Error>;
    /// The video for some words a person typed.
    async fn words(&self, words: &str) -> Result<SongMatch, Error>;
    /// The match an earlier search left for a song. `None` when there is none,
    /// no database, or no quick answer from it.
    async fn cached(&self, song: &Hint) -> Option<Cached>;
    /// Keep a match for next time. Failing to costs only the next search.
    async fn remember(&self, song: &Hint, found: &SongMatch);
    /// What YouTube's own API says of the video at `url`: quick, but it does
    /// not say whether the video can be played.
    async fn info(&self, url: &str) -> Result<ResolvedTrack<'static>, Error>;
    /// What yt-dlp says of `url`, with the stream it found on the way as the
    /// warm input.
    async fn ytdlp(&self, url: &str) -> Result<Resolved, CrackedError>;
    /// The Lavalink node, when one is configured and connected.
    fn node(&self) -> Option<(Arc<dyn NodeApi>, Route)>;
}

/// How to play a link, and what is known about it.
type Resolved = (PlaySource, AuxMetadata);

/// The pace songs are searched for at, over the whole bot: eight a second, so
/// that lists pasted in many servers at once are not a burst of requests from
/// one address. A song in the match cache takes no turn.
static SEARCHES: Pace = Pace::new(std::time::Duration::from_millis(125), 8);

/// The real steps.
struct Live {
    ct_client: CrackTrackClient<'static>,
    /// Where matches are kept; `None` without a database.
    matches: Option<sqlx::PgPool>,
}

#[async_trait]
impl Steps for Live {
    async fn song(&self, song: &Hint) -> Result<SongMatch, Error> {
        SEARCHES.turn().await;
        self.ct_client.find_song(song).await
    }

    async fn words(&self, words: &str) -> Result<SongMatch, Error> {
        SEARCHES.turn().await;
        self.ct_client.find_words(words).await
    }

    async fn cached(&self, song: &Hint) -> Option<Cached> {
        let pool = self.matches.as_ref()?;
        let cached = promptly(TrackMatch::get(pool, song)).await?;
        crack_metrics::match_cache(match &cached {
            Some(Cached { stale: false, .. }) => CacheOutcome::Hit,
            Some(Cached { stale: true, .. }) => CacheOutcome::Stale,
            None => CacheOutcome::Miss,
        });
        cached
    }

    async fn remember(&self, song: &Hint, found: &SongMatch) {
        if let Some(pool) = &self.matches {
            promptly(TrackMatch::put(pool, song, found)).await;
        }
    }

    async fn info(&self, url: &str) -> Result<ResolvedTrack<'static>, Error> {
        self.ct_client.resolve_url(url).await
    }

    async fn ytdlp(&self, url: &str) -> Result<Resolved, CrackedError> {
        // A blocked video is refused here, while its details are read, so they
        // are read through the proxy fallback.
        let mut input: Input = with_proxy_fallback(
            ytdl_for_url(http_utils::get_client_old().clone(), url)?.into(),
            url.to_owned(),
        );
        let metadata = input.aux_metadata().await?;
        let source = PlaySource::warmed(PlayLink::Url(url.to_owned()), warm_input(input));
        Ok((source, metadata))
    }

    fn node(&self) -> Option<(Arc<dyn NodeApi>, Route)> {
        let (node, route) = lavalink::active()?;
        Some((node, route))
    }
}

/// The lookup chain, in this process.
///
/// A song known by name is searched for once, and through the Lavalink node if
/// that finds nothing. A video link is asked about in
/// up to three places, stopping at the first that answers; one that will start
/// at once skips the first, whose answer would only delay the stream.
pub struct LocalBackend {
    steps: Arc<dyn Steps>,
}

impl LocalBackend {
    #[must_use]
    pub fn new(ct_client: CrackTrackClient<'static>, matches: Option<sqlx::PgPool>) -> Self {
        Self {
            steps: Arc::new(Live { ct_client, matches }),
        }
    }

    /// The video for a song its source describes: the one it was matched to
    /// before, or a search's. An old match is searched for again, and used
    /// only if that search fails.
    async fn song(&self, song: &Hint) -> Result<SongMatch, Error> {
        let old = match self.steps.cached(song).await {
            Some(Cached {
                found,
                stale: false,
            }) => return Ok(found),
            Some(Cached { found, stale: true }) => Some(found),
            None => None,
        };
        match (
            timed_step(LookupStep::Search, self.steps.song(song)).await,
            old,
        ) {
            // It was recognised once, and today's search has only a guess.
            (Ok(found), Some(old)) if found.score.is_none() && old.score.is_some() => Ok(old),
            (Ok(found), _) => {
                self.steps.remember(song, &found).await;
                Ok(found)
            },
            (Err(e), Some(old)) => {
                tracing::warn!("no search answer for {song:?}; using its old match: {e}");
                Ok(old)
            },
            (Err(e), None) => {
                let found = self
                    .on_the_node(|node| async move { find::song(node.as_ref(), song).await })
                    .await
                    .ok_or(e)?;
                self.steps.remember(song, &found).await;
                Ok(found)
            },
        }
    }

    /// The video for some words a person typed.
    async fn words(&self, words: &str) -> Result<SongMatch, Error> {
        match timed_step(LookupStep::Search, self.steps.words(words)).await {
            Ok(found) => Ok(found),
            Err(e) => self
                .on_the_node(|node| async move { find::words(node.as_ref(), words).await })
                .await
                .ok_or(e),
        }
    }

    /// Search through the Lavalink node, when one is configured, connected and
    /// the route is not `off`. `None` leaves the caller to return the original
    /// error; the node's own reason is logged (it carries no secret).
    async fn on_the_node<F, Fut>(&self, search: F) -> Option<SongMatch>
    where
        F: FnOnce(Arc<dyn NodeApi>) -> Fut,
        Fut: Future<Output = Result<SongMatch, String>>,
    {
        let (node, route) = self.steps.node()?;
        if route == Route::Off || !node.ready() {
            return None;
        }
        timed_step(LookupStep::Node, search(node))
            .await
            .inspect_err(|reason| tracing::warn!("Lavalink could not find it either: {reason}"))
            .ok()
    }

    /// The track a search picked.
    fn matched(found: Result<SongMatch, Error>) -> Result<Found, CrackedError> {
        let found = found.map_err(CrackedError::TrackFail)?;
        checked(&found.url)?;
        Ok(Found {
            source: PlaySource::url(found.url),
            metadata: Some(found.metadata),
            via: Via::Search(found.how),
        })
    }

    /// The track at `url`.
    async fn link(&self, url: &str, starts_now: bool) -> Result<Found, CrackedError> {
        if !starts_now {
            match timed_step(LookupStep::Info, self.steps.info(url)).await {
                Ok(resolved) => return found_of_info(&resolved),
                // 🪤 Say why before falling back: a step that fails on every
                // play once left no trace.
                Err(e) => tracing::warn!("no details for {url} from YouTube; asking yt-dlp: {e}"),
            }
        }
        let refused = match timed_step(LookupStep::Ytdlp, self.steps.ytdlp(url)).await {
            Ok((source, metadata)) => {
                return Ok(Found {
                    source,
                    metadata: Some(metadata),
                    via: Via::Link,
                })
            },
            Err(e) => e,
        };
        // The node may still play it (a signed-in account, a residential IP).
        // The user keeps yt-dlp's reason otherwise.
        self.rescue_on_lavalink(url).await.ok_or(refused)
    }

    /// `url` from the Lavalink node, when it is a YouTube link and one is
    /// configured, connected and the route is not `off`. `None` leaves the
    /// caller to return the original error; the node's own reason is logged
    /// (it carries no secret).
    async fn rescue_on_lavalink(&self, url: &str) -> Option<Found> {
        if source_of_url(url) != Source::Youtube {
            return None;
        }
        let (node, route) = self.steps.node()?;
        match timed_step(LookupStep::Node, rescue(node.as_ref(), route, url)).await {
            Ok((source, metadata)) => Some(Found {
                source,
                metadata: Some(metadata),
                via: Via::Node,
            }),
            Err(reason) => {
                tracing::warn!("Lavalink could not take {url} either: {reason}");
                None
            },
        }
    }
}

#[async_trait]
impl Backend for LocalBackend {
    async fn resolve(&self, lookup: Lookup) -> Result<Found, LookupError> {
        let begin = std::time::Instant::now();
        let result = match &lookup.query {
            QueryType::Keywords(words) => Self::matched(self.words(words).await),
            QueryType::Song(song) => Self::matched(self.song(song).await),
            QueryType::VideoLink(url) => self.link(url, lookup.starts_now).await,
            // These two arrive already found.
            QueryType::File(file) => Ok(Found {
                source: PlaySource::direct(file.url.to_string()),
                metadata: Some(AuxMetadata::default()),
                via: Via::Link,
            }),
            QueryType::NewYoutubeDl((ytdl, metadata)) => Ok(found_of_ytdl(ytdl, metadata)),
            QueryType::Songs(_) | QueryType::PlaylistLink(_) | QueryType::None => {
                Err(CrackedError::Other(NOT_ONE_TRACK))
            },
        };
        note_resolve(source_of(&lookup.query), &result, begin.elapsed());
        Ok(result?)
    }
}

/// A list, or nothing, was handed to a lookup, which finds one track.
const NOT_ONE_TRACK: &str = "That isn't a single track";

/// Check that yt-dlp may be given `url`: a track with any other link would
/// never play.
fn checked(url: &str) -> Result<(), CrackedError> {
    drop(ytdl_for_url(http_utils::get_client_old().clone(), url)?);
    Ok(())
}

/// A found track from what YouTube's API said of a link.
///
/// # Errors
/// The link is not one yt-dlp may be given.
fn found_of_info(resolved: &ResolvedTrack<'static>) -> Result<Found, CrackedError> {
    let url = resolved.get_url();
    checked(&url)?;
    Ok(Found {
        source: PlaySource::url(url),
        metadata: resolved.metadata.clone(),
        via: Via::Link,
    })
}

/// A found track from the yt-dlp source a link was already read with, which
/// rides along so it is not read twice. It plays in place of the link, so it
/// gets the proxy fallback here.
fn found_of_ytdl(ytdl: &YoutubeDl<'static>, metadata: &AuxMetadata) -> Found {
    let link = match &metadata.source_url {
        Some(url) => PlayLink::Url(url.clone()),
        None => PlayLink::Search(metadata.title.clone().unwrap_or_default()),
    };
    let mut input: Input = ytdl.clone().into();
    if let Some(url) = &metadata.source_url {
        input = with_proxy_fallback(input, url.clone());
    }
    Found {
        source: PlaySource::warmed(link, warm_input(input)),
        metadata: Some(metadata.clone()),
        via: Via::Link,
    }
}

/// A backend that answers from a table, for tests of what sits above one.
///
/// Each query is told apart by its label: the link, the keywords or the file
/// name. A label with no script succeeds with a track titled by it.
#[cfg(any(test, feature = "test-support"))]
pub use scripted::ScriptedBackend;

#[cfg(any(test, feature = "test-support"))]
mod scripted {
    use super::{Backend, Found, Lookup, LookupError, Via};
    use crate::music::player::PlaySource;
    use crack_common::errors::CrackedError;
    use crack_types::QueryType;
    use serenity::async_trait;
    use songbird::input::AuxMetadata;
    use std::{collections::HashMap, sync::Mutex, time::Duration};

    /// What one label does.
    #[derive(Clone, Copy, Default)]
    struct Script {
        delay: Option<Duration>,
        fails: bool,
        hangs: bool,
        /// Answered by the Lavalink node.
        rescued: bool,
    }

    /// See the module's docs: answers per query label, optionally after a
    /// delay, and records the lookups it was asked for, in order.
    #[derive(Default)]
    pub struct ScriptedBackend {
        scripts: Mutex<HashMap<String, Script>>,
        asked: Mutex<Vec<Lookup>>,
    }

    /// The text a query is scripted by.
    #[must_use]
    pub fn label(query: &QueryType) -> String {
        match query {
            QueryType::VideoLink(text)
            | QueryType::PlaylistLink(text)
            | QueryType::Keywords(text) => text.clone(),
            QueryType::Song(song) => song.search_text(),
            QueryType::Songs(songs) => format!("{} tracks", songs.len()),
            QueryType::File(file) => file.filename.to_string(),
            QueryType::NewYoutubeDl((_, metadata)) => metadata
                .title
                .clone()
                .or_else(|| metadata.source_url.clone())
                .unwrap_or_else(|| "track".to_owned()),
            QueryType::None => "track".to_owned(),
        }
    }

    impl ScriptedBackend {
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        fn script(self, label: &str, edit: impl FnOnce(&mut Script)) -> Self {
            edit(
                self.scripts
                    .lock()
                    .unwrap()
                    .entry(label.to_owned())
                    .or_default(),
            );
            self
        }

        /// `label` answers after `delay`.
        #[must_use]
        pub fn delay(self, label: &str, delay: Duration) -> Self {
            self.script(label, |s| s.delay = Some(delay))
        }

        /// `label` fails.
        #[must_use]
        pub fn failing(self, label: &str) -> Self {
            self.script(label, |s| s.fails = true)
        }

        /// `label`'s lookup never returns.
        #[must_use]
        pub fn hanging(self, label: &str) -> Self {
            self.script(label, |s| s.hangs = true)
        }

        /// `label` is answered by the Lavalink node ([`Via::Node`]).
        #[must_use]
        pub fn rescued(self, label: &str) -> Self {
            self.script(label, |s| s.rescued = true)
        }

        /// The lookups asked so far, in order.
        #[must_use]
        pub fn lookups(&self) -> Vec<Lookup> {
            self.asked.lock().unwrap().clone()
        }

        /// The labels asked so far, in order.
        #[must_use]
        pub fn asked(&self) -> Vec<String> {
            self.lookups().iter().map(|l| label(&l.query)).collect()
        }
    }

    #[async_trait]
    impl Backend for ScriptedBackend {
        async fn resolve(&self, lookup: Lookup) -> Result<Found, LookupError> {
            let name = label(&lookup.query);
            let script = self
                .scripts
                .lock()
                .unwrap()
                .get(&name)
                .copied()
                .unwrap_or_default();
            self.asked.lock().unwrap().push(lookup.clone());
            if script.hangs {
                std::future::pending::<()>().await;
            }
            if let Some(delay) = script.delay {
                tokio::time::sleep(delay).await;
            }
            if script.fails {
                return Err(CrackedError::Other("no luck").into());
            }
            let metadata = AuxMetadata {
                title: Some(name.clone()),
                ..AuxMetadata::default()
            };
            let via = if script.rescued { Via::Node } else { Via::Link };
            Ok(Found {
                source: PlaySource::url(format!("https://example.invalid/{name}")),
                metadata: Some(metadata),
                via,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::lavalink::{
        model::{LoadResult, Track, TrackInfo, UserData},
        node::{NodeError, NodeEvent, Subscription},
    };
    use crate::music::player::PlayLink;
    use crack_metrics::{names, testing::capture, MatchGrade, MatchVia};
    use serenity::all::GuildId;
    use songbird::input::HttpRequest;
    use std::sync::Mutex;
    use tokio::sync::mpsc::UnboundedReceiver;

    const VIDEO: &str = "https://www.youtube.com/watch?v=gated000001";

    /// A node that answers every load with one track, and counts the loads.
    struct Loader {
        asked: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl NodeApi for Loader {
        fn ready(&self) -> bool {
            true
        }
        async fn load(&self, identifier: &str) -> Result<LoadResult, NodeError> {
            self.asked.lock().unwrap().push(identifier.to_owned());
            let track = Track {
                encoded: "enc".into(),
                info: TrackInfo {
                    identifier: "gated000001".into(),
                    is_seekable: true,
                    author: "An Artist".into(),
                    length: 215_000,
                    is_stream: false,
                    title: "A Gated Song".into(),
                    uri: Some(VIDEO.into()),
                    artwork_url: None,
                    source_name: "youtube".into(),
                },
                user_data: UserData::default(),
            };
            Ok(if identifier.contains("search:") {
                LoadResult::Search(vec![track])
            } else {
                LoadResult::Track(track)
            })
        }
        async fn update(
            &self,
            _: GuildId,
            _: &crate::music::lavalink::model::PlayerUpdate,
        ) -> Result<(), NodeError> {
            unreachable!("rescue only loads")
        }
        async fn player(
            &self,
            _: GuildId,
        ) -> Result<crate::music::lavalink::model::PlayerInfo, NodeError> {
            unreachable!("rescue only loads")
        }
        async fn destroy(&self, _: GuildId) -> Result<(), NodeError> {
            unreachable!("rescue only loads")
        }
        fn subscribe(&self, _: GuildId) -> (Subscription, UnboundedReceiver<NodeEvent>) {
            unreachable!("rescue only loads")
        }
        fn unsubscribe(&self, _: GuildId, _: Subscription) {}
    }

    /// The steps, scripted. Each records what it was asked; one with no
    /// answer left panics, so a step asked twice fails the test.
    #[derive(Default)]
    struct Fake {
        search: Mutex<Option<Result<SongMatch, Error>>>,
        info: Mutex<Option<Result<ResolvedTrack<'static>, Error>>>,
        ytdlp: Mutex<Option<Result<Resolved, CrackedError>>>,
        cached: Option<Cached>,
        node: Option<Arc<Loader>>,
        calls: Mutex<Vec<String>>,
    }

    impl Fake {
        fn searching(answer: Result<SongMatch, Error>) -> Self {
            Self {
                search: Mutex::new(Some(answer)),
                ..Self::default()
            }
        }
        fn linking(
            info: Result<ResolvedTrack<'static>, Error>,
            ytdlp: Result<Resolved, CrackedError>,
        ) -> Self {
            Self {
                info: Mutex::new(Some(info)),
                ytdlp: Mutex::new(Some(ytdlp)),
                ..Self::default()
            }
        }
        fn remembering(mut self, title: &str, stale: bool) -> Self {
            self.cached = Some(Cached {
                found: hit(title),
                stale,
            });
            self
        }
        fn with_node(mut self) -> Self {
            self.node = Some(Arc::new(Loader {
                asked: Mutex::default(),
            }));
            self
        }
        fn asked(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    fn answer<T>(slot: &Mutex<Option<T>>) -> T {
        slot.lock().unwrap().take().expect("asked once")
    }

    #[async_trait]
    impl Steps for Fake {
        async fn song(&self, song: &Hint) -> Result<SongMatch, Error> {
            self.asked(format!("song {}", song.name()));
            answer(&self.search)
        }
        async fn words(&self, words: &str) -> Result<SongMatch, Error> {
            self.asked(format!("words {words}"));
            answer(&self.search)
        }
        async fn cached(&self, _: &Hint) -> Option<Cached> {
            self.asked("cache".to_owned());
            self.cached.clone()
        }
        async fn remember(&self, song: &Hint, found: &SongMatch) {
            self.asked(format!("remember {} as {}", song.name(), found.url));
        }
        async fn info(&self, _: &str) -> Result<ResolvedTrack<'static>, Error> {
            self.asked("info".to_owned());
            answer(&self.info)
        }
        async fn ytdlp(&self, _: &str) -> Result<Resolved, CrackedError> {
            self.asked("ytdlp".to_owned());
            answer(&self.ytdlp)
        }
        fn node(&self) -> Option<(Arc<dyn NodeApi>, Route)> {
            self.asked("node".to_owned());
            let node: Arc<dyn NodeApi> = self.node.clone()?;
            Some((node, Route::Fallback))
        }
    }

    fn named(title: &str) -> AuxMetadata {
        AuxMetadata {
            title: Some(title.to_owned()),
            source_url: Some(url_of(title)),
            ..AuxMetadata::default()
        }
    }

    fn url_of(title: &str) -> String {
        format!("https://www.youtube.com/watch?v={title}")
    }

    const STRONG: Matched = Matched {
        via: MatchVia::Ytdlp,
        grade: MatchGrade::Strong,
    };

    fn hit(title: &str) -> SongMatch {
        SongMatch {
            url: url_of(title),
            metadata: named(title),
            how: STRONG,
            score: Some(0.9),
        }
    }

    fn details(title: &str) -> ResolvedTrack<'static> {
        ResolvedTrack::default().with_metadata(named(title))
    }

    fn streamed(title: &str) -> Resolved {
        let warm = warm_input(HttpRequest::new(reqwest::Client::new(), url_of(title)).into());
        (
            PlaySource::warmed(PlayLink::Url(url_of(title)), warm),
            named(title),
        )
    }

    fn broken() -> Error {
        "operation timed out".into()
    }

    fn gated() -> CrackedError {
        CrackedError::Other("sign in")
    }

    fn lookup(query: QueryType) -> Lookup {
        Lookup {
            query,
            starts_now: false,
        }
    }

    fn words(words: &str) -> Lookup {
        lookup(QueryType::Keywords(words.to_owned()))
    }

    fn video() -> Lookup {
        lookup(QueryType::VideoLink(VIDEO.to_owned()))
    }

    fn over(steps: &Arc<Fake>) -> LocalBackend {
        let steps: Arc<dyn Steps> = steps.clone();
        LocalBackend { steps }
    }

    fn title_of(found: &Found) -> Option<&str> {
        found.metadata.as_ref()?.title.as_deref()
    }

    fn under_pressure() -> Lookup {
        lookup(QueryType::Song(Hint {
            title: "Under Pressure".into(),
            artists: vec!["Queen".into(), "David Bowie".into()],
            ..Hint::default()
        }))
    }

    #[tokio::test]
    async fn a_song_is_searched_for_once_and_its_match_kept() {
        let fake = Arc::new(Fake::searching(Ok(hit("up"))));
        let found = over(&fake).resolve(under_pressure()).await.expect("found");
        assert_eq!(found.via, Via::Search(STRONG));
        assert_eq!(title_of(&found), Some("up"));
        assert_eq!(found.source.link, PlayLink::Url(url_of("up")));
        assert_eq!(
            fake.calls(),
            [
                "cache".to_owned(),
                "song Queen - Under Pressure".to_owned(),
                format!("remember Queen - Under Pressure as {}", url_of("up")),
            ]
        );
    }

    /// They are not a song's name: "queen live" may mean anything tomorrow.
    #[tokio::test]
    async fn typed_words_are_searched_for_and_never_kept() {
        let fake = Arc::new(Fake::searching(Ok(hit("up"))).remembering("old", false));
        let found = over(&fake)
            .resolve(words("under pressure"))
            .await
            .expect("found");
        assert_eq!(title_of(&found), Some("up"));
        assert_eq!(fake.calls(), ["words under pressure"]);
    }

    #[tokio::test]
    async fn a_song_matched_before_is_not_searched_for() {
        let fake = Arc::new(Fake::default().remembering("old", false));
        let found = over(&fake).resolve(under_pressure()).await.expect("found");
        assert_eq!(found.source.link, PlayLink::Url(url_of("old")));
        assert_eq!(fake.calls(), ["cache"]);
    }

    #[tokio::test]
    async fn an_old_match_is_searched_for_again_and_stands_in_if_that_fails() {
        let better = Arc::new(Fake::searching(Ok(hit("new"))).remembering("old", true));
        let found = over(&better)
            .resolve(under_pressure())
            .await
            .expect("found");
        assert_eq!(title_of(&found), Some("new"));
        assert_eq!(better.calls().len(), 3, "the new one is kept");

        let down = Arc::new(Fake::searching(Err(broken())).remembering("old", true));
        let found = over(&down).resolve(under_pressure()).await.expect("found");
        assert_eq!(title_of(&found), Some("old"));
        assert_eq!(down.calls().len(), 2, "nothing new to keep");
    }

    #[tokio::test]
    async fn a_guess_does_not_replace_an_old_match_that_was_recognised() {
        let guess = SongMatch {
            score: None,
            ..hit("guess")
        };
        let fake = Arc::new(Fake::searching(Ok(guess)).remembering("old", true));
        let found = over(&fake).resolve(under_pressure()).await.expect("found");
        assert_eq!(title_of(&found), Some("old"));
        assert_eq!(fake.calls().len(), 2, "the guess is not kept");
    }

    /// The two resolvers used to search for the same words one after the
    /// other, each with both searchers: four searches to say "not found".
    #[tokio::test]
    async fn a_song_that_is_not_found_is_not_searched_for_again() {
        let fake = Arc::new(Fake::searching(Err("no results found".into())));
        let error = over(&fake)
            .resolve(words("nothing like it"))
            .await
            .expect_err("not found");
        assert_eq!(error.to_string(), "no results found");
        assert_eq!(fake.calls(), ["words nothing like it", "node"]);
    }

    /// The node's hit is an ordinary link: songbird plays it, and nobody is told
    /// that YouTube blocked theirs.
    #[tokio::test]
    async fn a_song_no_search_finds_is_looked_for_through_the_node_and_kept() {
        let fake = Arc::new(Fake::searching(Err("no results found".into())).with_node());
        let gated = lookup(QueryType::Song(Hint {
            title: "A Gated Song".into(),
            artists: vec!["An Artist".into()],
            duration: Some(std::time::Duration::from_secs(215)),
            ..Hint::default()
        }));
        let found = over(&fake).resolve(gated).await.expect("the node has it");
        assert_eq!(
            found.via,
            Via::Search(Matched {
                via: MatchVia::Lavalink,
                grade: MatchGrade::Strong,
            })
        );
        assert_eq!(found.source.link, PlayLink::Url(VIDEO.to_owned()));
        assert_eq!(
            fake.calls().last().unwrap(),
            &format!("remember An Artist - A Gated Song as {VIDEO}")
        );
        let node = fake.node.as_ref().unwrap();
        assert_eq!(
            node.asked.lock().unwrap().as_slice(),
            ["ytmsearch:A Gated Song An Artist"]
        );
    }

    #[tokio::test]
    async fn typed_words_no_search_finds_go_to_the_node_too() {
        let fake = Arc::new(Fake::searching(Err("no results found".into())).with_node());
        let found = over(&fake).resolve(words("gated")).await.expect("found");
        assert_eq!(title_of(&found), Some("A Gated Song"));
        assert_eq!(fake.calls(), ["words gated", "node"], "words are not kept");
    }

    /// Its reason is for the log: the user is told what the search said.
    #[tokio::test]
    async fn a_song_the_node_lacks_too_keeps_the_searchs_error() {
        let fake = Arc::new(Fake::searching(Err("no results found".into())).with_node());
        let unlike = lookup(QueryType::Song(Hint {
            title: "Something Else".into(),
            artists: vec!["Another Artist".into()],
            duration: Some(std::time::Duration::from_secs(400)),
            ..Hint::default()
        }));
        let error = over(&fake).resolve(unlike).await.expect_err("not it");
        assert_eq!(error.to_string(), "no results found");
    }

    /// What a search answers is untrusted: only an http(s) link may reach
    /// yt-dlp.
    #[tokio::test]
    async fn a_hit_that_is_not_a_link_is_refused() {
        let fake = Arc::new(Fake::searching(Ok(SongMatch {
            url: "--exec=true".into(),
            ..hit("x")
        })));
        assert!(over(&fake).resolve(words("x")).await.is_err());
    }

    #[tokio::test]
    async fn a_link_is_read_from_youtube_first() {
        let fake = Arc::new(Fake::linking(Ok(details("one")), Ok(streamed("two"))));
        let found = over(&fake).resolve(video()).await.expect("found");
        assert_eq!(found.via, Via::Link);
        assert_eq!(title_of(&found), Some("one"));
        assert!(found.source.warm.is_none());
        assert_eq!(fake.calls(), ["info"]);
    }

    /// The details from YouTube are of no use to a track that starts as soon
    /// as it is found: yt-dlp has to run before it can be heard either way, and
    /// what it finds rides along so it runs once.
    #[tokio::test]
    async fn a_link_that_starts_now_goes_straight_to_yt_dlp_and_keeps_its_stream() {
        let fake = Arc::new(Fake::linking(Ok(details("one")), Ok(streamed("two"))));
        let found = over(&fake)
            .resolve(Lookup {
                starts_now: true,
                ..video()
            })
            .await
            .expect("found");
        assert_eq!(title_of(&found), Some("two"));
        assert!(found.source.warm.is_some(), "yt-dlp would run again");
        assert_eq!(fake.calls(), ["ytdlp"]);
    }

    #[tokio::test]
    async fn a_link_youtube_says_nothing_of_is_read_by_yt_dlp() {
        let fake = Arc::new(Fake::linking(Err(broken()), Ok(streamed("two"))));
        let found = over(&fake).resolve(video()).await.expect("found");
        assert_eq!(found.via, Via::Link);
        assert_eq!(title_of(&found), Some("two"));
        assert_eq!(fake.calls(), ["info", "ytdlp"]);
    }

    #[tokio::test]
    async fn the_node_is_asked_for_a_youtube_link_nothing_else_could_read() {
        for starts_now in [false, true] {
            let fake = Arc::new(Fake::linking(Err(broken()), Err(gated())).with_node());
            let found = over(&fake)
                .resolve(Lookup {
                    starts_now,
                    ..video()
                })
                .await
                .expect("the node took it");
            assert_eq!(found.via, Via::Node);
            assert_eq!(title_of(&found), Some("A Gated Song"));
            assert_eq!(found.source.link, PlayLink::Lavalink(VIDEO.to_owned()));
            let node = fake.node.as_ref().unwrap();
            assert_eq!(node.asked.lock().unwrap().as_slice(), [VIDEO]);
        }
    }

    #[tokio::test]
    async fn the_node_is_never_asked_for_another_sites_link() {
        let fake = Arc::new(Fake::linking(Err(broken()), Err(gated())).with_node());
        let error = over(&fake)
            .resolve(lookup(QueryType::VideoLink(
                "https://soundcloud.com/a/b".into(),
            )))
            .await
            .expect_err("an error");
        assert_eq!(error.to_string(), "sign in");
        assert_eq!(fake.calls(), ["info", "ytdlp"]);
    }

    #[tokio::test]
    async fn with_no_node_the_user_is_told_why_yt_dlp_refused() {
        let fake = Arc::new(Fake::linking(Err(broken()), Err(gated())));
        let error = over(&fake).resolve(video()).await.expect_err("an error");
        assert_eq!(error.to_string(), "sign in");
        assert_eq!(fake.calls(), ["info", "ytdlp", "node"]);
    }

    /// A list is taken apart before its songs are looked up.
    #[tokio::test]
    async fn a_list_is_not_one_track() {
        for query in [
            QueryType::PlaylistLink("https://www.youtube.com/playlist?list=PL1".into()),
            QueryType::Songs(vec![Hint::default()]),
            QueryType::None,
        ] {
            let fake = Arc::new(Fake::default());
            assert!(over(&fake).resolve(lookup(query)).await.is_err());
            assert!(fake.calls().is_empty());
        }
    }

    #[tokio::test]
    async fn a_link_already_read_by_yt_dlp_is_not_read_again() {
        let ytdl = ytdl_for_url(reqwest::Client::new(), "https://soundcloud.com/a/b").unwrap();
        let metadata = AuxMetadata {
            source_url: Some("https://soundcloud.com/a/b".into()),
            ..named("a song")
        };
        let fake = Arc::new(Fake::default());
        let found = over(&fake)
            .resolve(lookup(QueryType::NewYoutubeDl((ytdl, metadata))))
            .await
            .expect("found");
        assert_eq!(
            found.source.link,
            PlayLink::Url("https://soundcloud.com/a/b".into())
        );
        assert!(found.source.warm.is_some());
        assert_eq!(title_of(&found), Some("a song"));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn only_a_searched_song_is_queued_as_matched() {
        let entry = |via| {
            Found {
                source: PlaySource::url(VIDEO),
                metadata: None,
                via,
            }
            .into_track(None)
            .into_new_entry()
            .entry
        };
        assert_eq!(entry(Via::Search(STRONG)).matched, Some(STRONG));
        assert_eq!(entry(Via::Link).matched, None);
        assert_eq!(entry(Via::Node).matched, None);
    }

    fn counted(
        fake: Fake,
        lookup: Lookup,
    ) -> (Result<Found, LookupError>, crack_metrics::testing::Captured) {
        let fake = Arc::new(fake);
        let backend = over(&fake);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        capture(|| rt.block_on(backend.resolve(lookup)))
    }

    #[test]
    fn a_step_dropped_before_it_ends_is_recorded_as_cut_off() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let ((), c) = capture(|| {
            rt.block_on(async {
                // As `Resolver::run` drops a lookup at its limit.
                let hung =
                    timed_step::<(), CrackedError>(LookupStep::Search, std::future::pending());
                assert!(
                    tokio::time::timeout(std::time::Duration::from_secs(60), hung)
                        .await
                        .is_err()
                );
            });
        });
        let samples = |outcome| {
            c.histogram(
                names::LOOKUP_STEP_DURATION,
                &[("step", "search"), ("outcome", outcome)],
            )
        };
        assert_eq!(samples("cut_off"), [60.0]);
        assert!(samples("ok").is_empty());
        assert!(samples("error").is_empty());
    }

    #[test]
    fn a_link_counts_as_one_resolve_however_many_steps_it_took() {
        let resolves = |c: &crack_metrics::testing::Captured, outcome| {
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", outcome)],
            )
        };
        let failures = |c: &crack_metrics::testing::Captured, reason| {
            c.counter(
                names::TRACK_FAILURES,
                &[("source", "youtube"), ("reason", reason)],
            )
        };

        let (found, c) = counted(Fake::linking(Err(broken()), Ok(streamed("two"))), video());
        assert!(found.is_ok());
        assert_eq!(resolves(&c, "ok"), Some(1));
        assert_eq!(resolves(&c, "error"), None);
        assert!(c.series().iter().all(|(n, _)| n != names::TRACK_FAILURES));

        // The node's answer is an answer.
        let (found, c) = counted(
            Fake::linking(Err(broken()), Err(gated())).with_node(),
            video(),
        );
        assert!(found.is_ok());
        assert_eq!(resolves(&c, "ok"), Some(1));
        assert!(c.series().iter().all(|(n, _)| n != names::TRACK_FAILURES));

        // The last step's reason, not the first's timeout.
        let (found, c) = counted(
            Fake::linking(
                Err(broken()),
                Err(CrackedError::Other("Sign in to confirm your age")),
            ),
            video(),
        );
        assert!(found.is_err());
        assert_eq!(resolves(&c, "error"), Some(1));
        assert_eq!(resolves(&c, "ok"), None);
        assert_eq!(failures(&c, "gated"), Some(1));
        assert_eq!(failures(&c, "timeout"), None);
    }

    #[test]
    fn a_lookup_error_reads_as_the_text_the_user_always_saw() {
        let failed = LookupError::Failed(CrackedError::Other("no results"));
        assert_eq!(
            failed.to_string(),
            CrackedError::Other("no results").to_string()
        );
        assert_eq!(LookupError::TimedOut.to_string(), "The lookup timed out");
        assert_eq!(
            LookupError::Unavailable("down".into()).to_string(),
            "The lookup service is unavailable: down"
        );
    }

    #[test]
    fn a_lookup_error_becomes_the_same_cracked_error_text() {
        let to_text = |e: LookupError| CrackedError::from(e).to_string();
        assert_eq!(
            to_text(LookupError::Failed(CrackedError::Other("sign in"))),
            "sign in"
        );
        assert_eq!(to_text(LookupError::TimedOut), "The lookup timed out");
        assert_eq!(
            to_text(LookupError::Unavailable("down".into())),
            "The lookup service is unavailable"
        );
        assert!(matches!(
            CrackedError::from(LookupError::Failed(CrackedError::Other("x"))),
            CrackedError::Other("x")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn the_scripted_backend_answers_delays_and_records() {
        let backend = ScriptedBackend::new()
            .delay("slow", std::time::Duration::from_secs(5))
            .failing("bad");
        let ask = words;

        let found = backend.resolve(ask("fast")).await.expect("found");
        assert_eq!(
            found.metadata.as_ref().and_then(|m| m.title.as_deref()),
            Some("fast")
        );

        assert!(backend.resolve(ask("bad")).await.is_err());

        let begin = tokio::time::Instant::now();
        backend.resolve(ask("slow")).await.expect("found");
        assert_eq!(begin.elapsed(), std::time::Duration::from_secs(5));

        assert_eq!(backend.asked(), ["fast", "bad", "slow"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_label_never_answers() {
        let backend = ScriptedBackend::new().hanging("stuck");
        let asked = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            backend.resolve(words("stuck")),
        )
        .await;
        assert!(asked.is_err());
        assert_eq!(backend.asked(), ["stuck"]);
    }
}
