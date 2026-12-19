//! Looking a query up: a query in, a playable link and its metadata out.
//!
//! [`Backend`] is the one seam every `/play` lookup goes through. It takes
//! plain data and knows nothing of Discord: no command context, no reply. What
//! the user must be told (the Lavalink rescue notice) is reported in
//! [`Found::via`] and said by the caller. [`LocalBackend`] is the lookup chain
//! the bot has always run in-process.

use crate::http_utils;
use crate::music::{
    lavalink::{self, node::NodeApi, rescue::rescue, Route},
    player::PlaySource,
    queue::{build_track, new_track, QueuedTrack, TrackReadyData},
    NewQueryType,
};
use crack_common::errors::{CrackedError, Error};
use crack_metrics::{FailureReason, ResolveOutcome, Source};
use crack_testing::{CrackTrackClient, ResolvedTrack};
use crack_types::{NewAuxMetadata, QueryType};
use serenity::all::UserId;
use serenity::async_trait;
use songbird::input::AuxMetadata;
use std::sync::Arc;

/// Which chain a lookup runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum For {
    /// The back of the queue: `ct_client`, then `get_track_source_and_metadata`,
    /// then the Lavalink node.
    Back,
    /// The front of the queue: `get_track_source_and_metadata` only.
    Front,
}

/// One query to look up, and who asked.
#[derive(Debug, Clone)]
pub struct Lookup {
    pub query: QueryType,
    pub user: UserId,
    /// The requester's name, for the play log and the Lavalink entry.
    pub username: String,
    pub at: For,
}

/// Which step answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// `ct_client`.
    Client,
    /// `get_track_source_and_metadata`, after `ct_client` failed (or alone, for
    /// [`For::Front`]).
    Fallback,
    /// The Lavalink node, after both failed. The caller tells the user.
    Node,
}

/// What the play log is given: the three arguments of `queue_metadata_write`.
#[derive(Debug, Clone)]
pub struct PlayLogLine {
    pub metadata: AuxMetadata,
    pub user_id: Option<UserId>,
    pub username: Option<String>,
}

/// A found track.
pub struct Found {
    pub track: QueuedTrack,
    /// `None` when the lookup produced no metadata, as `ct_client` may not:
    /// there is nothing to log, and the track still plays.
    pub log: Option<PlayLogLine>,
    pub via: Via,
}

/// Where a lookup is answered.
#[async_trait]
pub trait Backend: Send + Sync {
    /// # Errors
    /// Every step failed: the last one's error.
    async fn resolve(&self, lookup: Lookup) -> Result<Found, CrackedError>;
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
        | QueryType::KeywordList(_)
        | QueryType::YoutubeSearch(_)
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

/// Record ONE resolve for a track that may have taken two attempts: `first` is the
/// `ct_client` attempt and `fallback` the `ready_query` attempt, run only when the
/// first failed. The recorded outcome, failure reason and time are the final
/// attempt's, over `total` wall time, so a failure the fallback recovered from is
/// never shown to a user and is not counted.
pub fn note_resolve_attempts<A, E1: std::fmt::Display, B, E2: std::fmt::Display>(
    source: Source,
    first: &Result<A, E1>,
    fallback: Option<&Result<B, E2>>,
    total: std::time::Duration,
) {
    match (first, fallback) {
        (Ok(_), _) => crack_metrics::track_resolved(source, ResolveOutcome::Ok, total),
        (Err(_), Some(last)) => note_resolve(source, last, total),
        (Err(e), None) => note_resolve(source, &Err::<(), _>(e), total),
    }
}

/// The link a YouTube video query names, if the Lavalink node may be asked
/// for it when both resolvers fail: a single video link on YouTube's hosts.
/// Searches, playlists, files and other sites are not.
#[must_use]
pub fn lavalink_link(query: &QueryType) -> Option<&str> {
    match query {
        QueryType::VideoLink(url) if source_of_url(url) == Source::Youtube => Some(url),
        _ => None,
    }
}

/// The three steps of the local chain, behind a seam so a test touches no
/// network.
#[async_trait]
trait Steps: Send + Sync {
    /// `ct_client`.
    async fn client(&self, query: &QueryType) -> Result<ResolvedTrack<'static>, Error>;
    /// `get_track_source_and_metadata`, as the user's own track.
    async fn fallback(&self, lookup: &Lookup) -> Result<TrackReadyData, CrackedError>;
    /// The Lavalink node, when one is configured and connected.
    fn node(&self) -> Option<(Arc<dyn NodeApi>, Route)>;
}

/// The real steps.
struct Live {
    ct_client: CrackTrackClient<'static>,
}

#[async_trait]
impl Steps for Live {
    async fn client(&self, query: &QueryType) -> Result<ResolvedTrack<'static>, Error> {
        self.ct_client.resolve_track(query.clone()).await
    }

    async fn fallback(&self, lookup: &Lookup) -> Result<TrackReadyData, CrackedError> {
        let qt = NewQueryType(lookup.query.clone());
        let (source, metadata_vec): (PlaySource, Vec<NewAuxMetadata>) =
            qt.get_track_source_and_metadata(None).await?;
        let metadata = match metadata_vec.first() {
            Some(x) => x.clone(),
            None => {
                return Err(CrackedError::Other("metadata.first() failed"));
            },
        };
        Ok(TrackReadyData {
            source,
            metadata,
            user_id: Some(lookup.user),
            username: Some(lookup.username.clone()),
        })
    }

    fn node(&self) -> Option<(Arc<dyn NodeApi>, Route)> {
        let (node, route) = lavalink::active()?;
        Some((node, route))
    }
}

/// Today's lookup chain, in this process.
pub struct LocalBackend {
    steps: Arc<dyn Steps>,
}

impl LocalBackend {
    #[must_use]
    pub fn new(ct_client: CrackTrackClient<'static>) -> Self {
        Self {
            steps: Arc::new(Live { ct_client }),
        }
    }

    /// A queue entry for a link both resolvers failed on, from the Lavalink
    /// node, when one is configured, connected and the route is not `off`.
    /// `None` leaves the caller to return the original resolve error; the
    /// node's own reason is logged (it carries no secret).
    async fn rescue_on_lavalink(&self, lookup: &Lookup) -> Option<TrackReadyData> {
        let url = lavalink_link(&lookup.query)?;
        let (node, route) = self.steps.node()?;
        match rescue(
            node.as_ref(),
            route,
            url,
            Some(lookup.user),
            Some(lookup.username.clone()),
        )
        .await
        {
            Ok(ready) => Some(ready),
            Err(reason) => {
                tracing::warn!("Lavalink could not take {url} either: {reason}");
                None
            },
        }
    }

    /// Resolve for the back of the queue: `ct_client`, then the `ready_query`
    /// fallback, then the Lavalink node.
    async fn resolve_back(&self, lookup: &Lookup) -> Result<Found, CrackedError> {
        let query_type = &lookup.query;
        let source = source_of(query_type);
        let begin = std::time::Instant::now();
        let attempt = self.steps.client(query_type).await;
        let fallback = match &attempt {
            Ok(_) => None,
            // 🪤 Say why before falling back. This once matched `e1.into()` as
            // an `Option` -- always `Some`, since `e1` is a boxed error -- and
            // dropped it, so a resolver failing on every play left no trace.
            Err(e1) => {
                tracing::warn!(
                    "ct_client could not resolve {query_type:?}, falling back to ready_query: {e1}"
                );
                Some(self.steps.fallback(lookup).await)
            },
        };
        // Both resolvers failed: the Lavalink node may still play it (a signed-in
        // account, a residential IP). The user keeps the original error otherwise.
        let rescued = match &fallback {
            Some(Err(_)) => self.rescue_on_lavalink(lookup).await,
            _ => None,
        };
        if let Some(ready) = rescued {
            crack_metrics::track_resolved(source, ResolveOutcome::Ok, begin.elapsed());
            return Ok(found_of_ready(ready, Via::Node));
        }
        // One resolve per user track: the final outcome over both attempts' wall time.
        note_resolve_attempts(source, &attempt, fallback.as_ref(), begin.elapsed());
        match (attempt, fallback) {
            (Ok(resolved), _) => found_of_resolved(resolved.with_user_id(lookup.user), lookup),
            (Err(_), Some(readied)) => Ok(found_of_ready(readied?, Via::Fallback)),
            // The fallback runs exactly when the first attempt failed.
            (Err(_), None) => Err(CrackedError::Other("no fallback after a failed resolve")),
        }
    }

    /// Resolve for the front of the queue: `ready_query` only.
    async fn resolve_front(&self, lookup: &Lookup) -> Result<Found, CrackedError> {
        let begin = std::time::Instant::now();
        let readied = self.steps.fallback(lookup).await;
        note_resolve(source_of(&lookup.query), &readied, begin.elapsed());
        Ok(found_of_ready(readied?, Via::Fallback))
    }
}

#[async_trait]
impl Backend for LocalBackend {
    async fn resolve(&self, lookup: Lookup) -> Result<Found, CrackedError> {
        match lookup.at {
            For::Back => self.resolve_back(&lookup).await,
            For::Front => self.resolve_front(&lookup).await,
        }
    }
}

/// A found track from a link-first resolver, as the caller will queue and log it.
fn found_of_ready(ready: TrackReadyData, via: Via) -> Found {
    let TrackReadyData {
        source,
        metadata,
        user_id,
        username,
    } = ready;
    let NewAuxMetadata(aux) = metadata.clone();
    Found {
        track: new_track(source, Some(metadata.into()), user_id),
        log: Some(PlayLogLine {
            metadata: aux,
            user_id,
            username,
        }),
        via,
    }
}

/// A found track from `ct_client`.
///
/// 🪤 [`ResolvedTrack`] carries no username -- it is built by `ct_client`,
/// which never saw the invoking message -- so the requester's name comes from
/// the lookup. Passing `None` instead would write every play under an empty
/// username.
fn found_of_resolved(
    resolved: ResolvedTrack<'static>,
    lookup: &Lookup,
) -> Result<Found, CrackedError> {
    let track = build_track(&resolved, http_utils::get_client_old())?;
    let log = resolved.metadata.map(|metadata| PlayLogLine {
        metadata,
        user_id: Some(resolved.user_id),
        username: Some(lookup.username.clone()),
    });
    Ok(Found {
        track,
        log,
        via: Via::Client,
    })
}

/// A backend that answers from a table, for tests of what sits above one.
///
/// Each query is told apart by its label: the link, the keywords or the file
/// name. A label with no script succeeds with a track titled by it.
#[cfg(any(test, feature = "test-support"))]
pub use scripted::ScriptedBackend;

#[cfg(any(test, feature = "test-support"))]
mod scripted {
    use super::{Backend, For, Found, Lookup, PlayLogLine, Via};
    use crate::music::{player::PlaySource, queue::new_track};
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
            | QueryType::Keywords(text)
            | QueryType::YoutubeSearch(text) => text.clone(),
            QueryType::KeywordList(list) => format!("{} tracks", list.len()),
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
        async fn resolve(&self, lookup: Lookup) -> Result<Found, CrackedError> {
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
                return Err(CrackedError::Other("no luck"));
            }
            let metadata = AuxMetadata {
                title: Some(name.clone()),
                ..AuxMetadata::default()
            };
            let via = match (script.rescued, lookup.at) {
                (true, _) => Via::Node,
                (false, For::Back) => Via::Client,
                (false, For::Front) => Via::Fallback,
            };
            Ok(Found {
                track: new_track(
                    PlaySource::url(format!("https://example.invalid/{name}")),
                    Some(metadata.clone()),
                    Some(lookup.user),
                ),
                log: Some(PlayLogLine {
                    metadata,
                    user_id: Some(lookup.user),
                    username: Some(lookup.username),
                }),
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
    use crack_metrics::{names, testing::capture};
    use serenity::all::GuildId;
    use std::sync::Mutex;
    use tokio::sync::mpsc::UnboundedReceiver;

    const VIDEO: &str = "https://www.youtube.com/watch?v=gated000001";
    const USER: UserId = UserId::new(42);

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
            Ok(LoadResult::Track(Track {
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
            }))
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

    /// The three steps, scripted; each records that it was asked.
    struct Fake {
        client: Mutex<Option<Result<ResolvedTrack<'static>, Error>>>,
        fallback: Mutex<Option<Result<TrackReadyData, CrackedError>>>,
        node: Option<Arc<Loader>>,
        calls: Mutex<Vec<&'static str>>,
    }

    impl Fake {
        fn new(
            client: Result<ResolvedTrack<'static>, Error>,
            fallback: Result<TrackReadyData, CrackedError>,
        ) -> Self {
            Self {
                client: Mutex::new(Some(client)),
                fallback: Mutex::new(Some(fallback)),
                node: None,
                calls: Mutex::default(),
            }
        }
        fn with_node(mut self) -> Self {
            self.node = Some(Arc::new(Loader {
                asked: Mutex::default(),
            }));
            self
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Steps for Fake {
        async fn client(&self, _: &QueryType) -> Result<ResolvedTrack<'static>, Error> {
            self.calls.lock().unwrap().push("client");
            self.client
                .lock()
                .unwrap()
                .take()
                .expect("client asked once")
        }
        async fn fallback(&self, _: &Lookup) -> Result<TrackReadyData, CrackedError> {
            self.calls.lock().unwrap().push("fallback");
            self.fallback
                .lock()
                .unwrap()
                .take()
                .expect("fallback asked once")
        }
        fn node(&self) -> Option<(Arc<dyn NodeApi>, Route)> {
            self.calls.lock().unwrap().push("node");
            let node: Arc<dyn NodeApi> = self.node.clone()?;
            Some((node, Route::Fallback))
        }
    }

    fn resolved(title: &str) -> ResolvedTrack<'static> {
        ResolvedTrack {
            metadata: Some(AuxMetadata {
                title: Some(title.to_owned()),
                source_url: Some(format!("https://www.youtube.com/watch?v={title}")),
                ..AuxMetadata::default()
            }),
            ..ResolvedTrack::default()
        }
    }

    fn ready(title: &str) -> TrackReadyData {
        TrackReadyData {
            source: PlaySource::url(format!("https://www.youtube.com/watch?v={title}")),
            metadata: NewAuxMetadata(AuxMetadata {
                title: Some(title.to_owned()),
                ..AuxMetadata::default()
            }),
            user_id: Some(USER),
            username: Some("Ada".to_owned()),
        }
    }

    fn broken() -> Error {
        "operation timed out".into()
    }

    fn lookup(query: QueryType, at: For) -> Lookup {
        Lookup {
            query,
            user: USER,
            username: "Ada".to_owned(),
            at,
        }
    }

    fn back(query: QueryType) -> Lookup {
        lookup(query, For::Back)
    }

    fn over(steps: &Arc<Fake>) -> LocalBackend {
        let steps: Arc<dyn Steps> = steps.clone();
        LocalBackend { steps }
    }

    fn link_of(found: Found) -> PlayLink {
        found.track.into_new_entry().source.link
    }

    #[tokio::test]
    async fn the_client_answers_first_and_nothing_else_is_asked() {
        let fake = Arc::new(Fake::new(Ok(resolved("one")), Ok(ready("two"))));
        let found = over(&fake)
            .resolve(back(QueryType::Keywords("one".into())))
            .await
            .expect("found");
        assert_eq!(found.via, Via::Client);
        assert_eq!(fake.calls(), ["client"]);
    }

    #[tokio::test]
    async fn a_failed_client_falls_back() {
        let fake = Arc::new(Fake::new(Err(broken()), Ok(ready("two"))));
        let found = over(&fake)
            .resolve(back(QueryType::Keywords("two".into())))
            .await
            .expect("found");
        assert_eq!(found.via, Via::Fallback);
        assert_eq!(fake.calls(), ["client", "fallback"]);
        let log = found.log.clone().expect("a log line");
        assert_eq!(log.metadata.title.as_deref(), Some("two"));
        assert_eq!(
            link_of(found),
            PlayLink::Url("https://www.youtube.com/watch?v=two".to_owned())
        );
    }

    #[tokio::test]
    async fn both_failing_asks_the_node_for_a_youtube_video_link() {
        let fake =
            Arc::new(Fake::new(Err(broken()), Err(CrackedError::Other("sign in"))).with_node());
        let found = over(&fake)
            .resolve(back(QueryType::VideoLink(VIDEO.into())))
            .await
            .expect("the node took it");
        assert_eq!(found.via, Via::Node);
        let log = found.log.clone().expect("a log line");
        assert_eq!(log.user_id, Some(USER));
        assert_eq!(log.username.as_deref(), Some("Ada"));
        assert_eq!(link_of(found), PlayLink::Lavalink(VIDEO.to_owned()));
        let node = fake.node.as_ref().unwrap();
        assert_eq!(node.asked.lock().unwrap().as_slice(), [VIDEO]);
    }

    #[tokio::test]
    async fn both_failing_on_a_search_or_playlist_never_asks_the_node() {
        for query in [
            QueryType::Keywords("a song".into()),
            QueryType::PlaylistLink("https://www.youtube.com/playlist?list=PL1".into()),
        ] {
            let fake = Arc::new(
                Fake::new(Err(broken()), Err(CrackedError::Other("no results"))).with_node(),
            );
            let error = over(&fake)
                .resolve(back(query))
                .await
                .err()
                .expect("an error");
            assert_eq!(
                error.to_string(),
                CrackedError::Other("no results").to_string()
            );
            assert_eq!(fake.calls(), ["client", "fallback"]);
            assert!(fake.node.as_ref().unwrap().asked.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn both_failing_with_no_node_returns_the_fallbacks_error() {
        let fake = Arc::new(Fake::new(
            Err(broken()),
            Err(CrackedError::Other("sign in")),
        ));
        let error = over(&fake)
            .resolve(back(QueryType::VideoLink(VIDEO.into())))
            .await
            .err()
            .expect("an error");
        assert_eq!(
            error.to_string(),
            CrackedError::Other("sign in").to_string()
        );
        assert_eq!(fake.calls(), ["client", "fallback", "node"]);
    }

    #[tokio::test]
    async fn the_front_chain_is_the_fallback_only() {
        let fake = Arc::new(Fake::new(Ok(resolved("one")), Ok(ready("two"))));
        let found = over(&fake)
            .resolve(lookup(QueryType::Keywords("two".into()), For::Front))
            .await
            .expect("found");
        assert_eq!(found.via, Via::Fallback);
        assert_eq!(fake.calls(), ["fallback"]);
    }

    #[tokio::test]
    async fn the_front_chain_failing_is_the_fallbacks_error_and_asks_no_node() {
        let fake = Arc::new(
            Fake::new(Ok(resolved("one")), Err(CrackedError::Other("sign in"))).with_node(),
        );
        let error = over(&fake)
            .resolve(lookup(QueryType::VideoLink(VIDEO.into()), For::Front))
            .await
            .err()
            .expect("an error");
        assert_eq!(
            error.to_string(),
            CrackedError::Other("sign in").to_string()
        );
        assert_eq!(fake.calls(), ["fallback"]);
    }

    fn counted(
        fake: Fake,
        query: QueryType,
    ) -> (
        Result<Found, CrackedError>,
        crack_metrics::testing::Captured,
    ) {
        let fake = Arc::new(fake);
        let backend = over(&fake);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        capture(|| rt.block_on(backend.resolve(back(query))))
    }

    #[test]
    fn one_resolve_is_counted_over_both_attempts() {
        let (found, c) = counted(
            Fake::new(Err(broken()), Ok(ready("two"))),
            QueryType::Keywords("two".into()),
        );
        assert!(found.is_ok());
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "ok")]
            ),
            Some(1)
        );
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "error")]
            ),
            None
        );
        assert!(c.series().iter().all(|(n, _)| n != names::TRACK_FAILURES));

        let (found, c) = counted(
            Fake::new(
                Err(broken()),
                Err(CrackedError::Other("no results found for 'x'")),
            ),
            QueryType::Keywords("x".into()),
        );
        assert!(found.is_err());
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "error")]
            ),
            Some(1)
        );
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "ok")]
            ),
            None
        );
        assert_eq!(
            c.counter(
                names::TRACK_FAILURES,
                &[("source", "youtube"), ("reason", "no_results")]
            ),
            Some(1)
        );
        assert_eq!(
            c.counter(
                names::TRACK_FAILURES,
                &[("source", "youtube"), ("reason", "timeout")]
            ),
            None
        );
    }

    #[test]
    fn a_node_rescue_counts_one_ok_resolve_and_no_failure() {
        let (found, c) = counted(
            Fake::new(Err(broken()), Err(CrackedError::Other("sign in"))).with_node(),
            QueryType::VideoLink(VIDEO.into()),
        );
        assert_eq!(found.ok().map(|f| f.via), Some(Via::Node));
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "ok")]
            ),
            Some(1)
        );
        assert!(c.series().iter().all(|(n, _)| n != names::TRACK_FAILURES));
    }

    #[tokio::test]
    async fn the_log_line_carries_the_requesting_user_and_name() {
        let fake = Arc::new(Fake::new(Ok(resolved("one")), Ok(ready("two"))));
        let found = over(&fake)
            .resolve(back(QueryType::Keywords("one".into())))
            .await
            .expect("found");
        assert_eq!(found.via, Via::Client);
        let log = found.log.expect("a log line");
        assert_eq!(log.user_id, Some(USER));
        assert_eq!(log.username.as_deref(), Some("Ada"));
        assert_eq!(log.metadata.title.as_deref(), Some("one"));

        let fake = Arc::new(Fake::new(Err(broken()), Ok(ready("two"))));
        let found = over(&fake)
            .resolve(back(QueryType::Keywords("two".into())))
            .await
            .expect("found");
        assert_eq!(found.via, Via::Fallback);
        let log = found.log.expect("a log line");
        assert_eq!(log.user_id, Some(USER));
        assert_eq!(log.username.as_deref(), Some("Ada"));
    }

    #[tokio::test]
    async fn a_client_track_with_no_metadata_has_no_log_line() {
        let bare = ResolvedTrack {
            metadata: None,
            search_video: None,
            ..resolved("x")
        };
        let bare = ResolvedTrack {
            details: None,
            ..bare
        };
        // No metadata and no details: the link is the unknown-URL stand-in,
        // which is still an http(s) link.
        let fake = Arc::new(Fake::new(Ok(bare), Ok(ready("two"))));
        let found = over(&fake)
            .resolve(back(QueryType::Keywords("x".into())))
            .await
            .expect("found");
        assert_eq!(found.via, Via::Client);
        assert!(found.log.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_scripted_backend_answers_delays_and_records() {
        let backend = ScriptedBackend::new()
            .delay("slow", std::time::Duration::from_secs(5))
            .failing("bad");
        let ask = |q: &str| lookup(QueryType::Keywords(q.into()), For::Back);

        let found = backend.resolve(ask("fast")).await.expect("found");
        let log = found.log.clone().expect("a log line");
        assert_eq!(log.metadata.title.as_deref(), Some("fast"));
        assert_eq!(log.user_id, Some(USER));
        assert_eq!(log.username.as_deref(), Some("Ada"));

        assert!(backend.resolve(ask("bad")).await.is_err());

        let begin = tokio::time::Instant::now();
        backend.resolve(ask("slow")).await.expect("found");
        assert_eq!(begin.elapsed(), std::time::Duration::from_secs(5));

        assert_eq!(backend.asked(), ["fast", "bad", "slow"]);
        assert_eq!(backend.lookups()[2].user, USER);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_label_never_answers() {
        let backend = ScriptedBackend::new().hanging("stuck");
        let asked = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            backend.resolve(lookup(QueryType::Keywords("stuck".into()), For::Back)),
        )
        .await;
        assert!(asked.is_err());
        assert_eq!(backend.asked(), ["stuck"]);
    }
}
