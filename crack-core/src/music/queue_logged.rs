//! The queue's entry points that take a poise `Context`: they log what was
//! queued, clear autoplay's buffer and redraw the queue messages. The
//! primitives they call stay in `queue.rs`, which re-exports this file.

use super::queue::{
    build_track, enqueue_resolved_tracks_at, enqueue_resolved_tracks_back, new_track, ListLoad,
    QueuedTrack, TrackReadyData,
};
use crate::music::from_ctx::ActorFromCtx;
use crate::{
    errors::{verify, CrackedError},
    handlers::track_end::update_queue_messages,
    http_utils::{self, CacheHttpExt},
    messaging::{
        courier::{self, PoiseReplies, ReplySink},
        message::CrackedMessage,
        render::RenderCx,
    },
    music::{audit::Actor, NewQueryType, PlaybackOwner, QueueGuard},
    poise_ext::ContextExt,
    Context as CrackContext, Error,
};
use crack_metrics::{FailureReason, ResolveOutcome, Source};
use crack_music::music::guild_queue::{Place, Reservation};
use crack_music::music::ops::{self, Filled};
use crack_music::music::player::PlaySource;
use crack_music::music::view::{QueueEntry, QueueView, Requester};
use crack_music::music::MusicData;
use crack_testing::{CrackTrackClient, ResolvedTrack};
use crack_types::{NewAuxMetadata, QueryType};
use futures::StreamExt;
use serenity::all::GuildId;
use serenity::all::Message;

/// Which source a query belongs to, for the playback metrics.
///
/// Every variant is named, so a new one forces a decision here. A pasted Spotify
/// link is turned into keyword searches before it gets this far, so it counts as
/// `Youtube`, which is where it is searched and played. `Spotify` is returned only
/// for a `VideoLink` / `NewYoutubeDl` URL whose host is Spotify's.
fn source_of(query: &QueryType) -> Source {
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
fn source_of_url(url: &str) -> Source {
    match url::Url::parse(url) {
        Ok(parsed) => Source::from_host(parsed.host_str()),
        Err(_) => Source::Other,
    }
}

/// Record one resolve attempt: its outcome and wall time, and on `Err` the
/// bucketed reason.
fn note_resolve<T, E: std::fmt::Display>(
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
fn note_resolve_attempts<A, E1: std::fmt::Display, B, E2: std::fmt::Display>(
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

/// Count tracks accepted for playback in `guild_id`.
fn note_started(sources: impl IntoIterator<Item = Source>, guild_id: GuildId) {
    for source in sources {
        crack_metrics::track_started(source, guild_id.get());
    }
}

/// [`CrackTrackClient::resolve_track_many_observed`] with a metric per lookup:
/// each query's own result counts (a 30-track list records 30 resolves). Each
/// kept track's source comes back too, in no particular order: callers only
/// count them.
async fn resolve_many_noted(
    client: &CrackTrackClient<'static>,
    queries: Vec<QueryType>,
) -> Result<(Vec<Source>, Vec<ResolvedTrack<'static>>), Error> {
    let kept_sources = std::sync::Mutex::new(Vec::new());
    let tracks = client
        .resolve_track_many_observed(queries, |query, result, elapsed| {
            let source = source_of(query);
            note_resolve(source, result, elapsed);
            if result.is_ok() {
                if let Ok(mut sources) = kept_sources.lock() {
                    sources.push(source);
                }
            }
        })
        .await?;
    let sources = kept_sources.into_inner().unwrap_or_default();
    Ok((sources, tracks))
}

/// The link a YouTube video query names, if the Lavalink node may be asked
/// for it when both resolvers fail: a single video link on YouTube's hosts.
/// Searches, playlists, files and other sites are not.
fn lavalink_link(query: &QueryType) -> Option<&str> {
    match query {
        QueryType::VideoLink(url) if source_of_url(url) == Source::Youtube => Some(url),
        _ => None,
    }
}

/// Where a listener can donate a throwaway Google account to the Lavalink
/// pool. Unset or blank leaves the link out of [`rescue_notice`].
const DONATE_URL_VAR: &str = "LAVALINK_DONATE_URL";

/// What the user is told when the node took a link YouTube refused the bot.
fn rescue_notice(donate_url: Option<&str>) -> String {
    let ask = "YouTube blocked your link, but our new lavalink-ops system figured it out. \
               If you appreciate this, please consider sacrificing your throwaway Google \
               account on the altar of free music";
    match donate_url.map(str::trim).filter(|u| !u.is_empty()) {
        Some(url) => format!("{ask} here: <{url}>"),
        None => format!("{ask}."),
    }
}

/// A queue entry for a link both resolvers failed on, from the Lavalink node,
/// when one is configured, connected and the route is not `off`. `None`
/// leaves the caller to return the original resolve error; the node's own
/// reason is logged (it carries no secret).
async fn rescue_on_lavalink(ctx: CrackContext<'_>, query: &QueryType) -> Option<TrackReadyData> {
    let url = lavalink_link(query)?;
    let (node, route) = crack_music::music::lavalink::active()?;
    let user_id = ctx.author().id;
    let username = ctx.user_id_to_username_or_default(user_id).await;
    match crack_music::music::lavalink::rescue::rescue(
        node.as_ref(),
        route,
        url,
        Some(user_id),
        Some(username),
    )
    .await
    {
        Ok(ready) => {
            // A lost notice must not cost the user the track.
            let donate = std::env::var(DONATE_URL_VAR).ok();
            let notice = CrackedMessage::Other(rescue_notice(donate.as_deref()));
            if let Err(e) = courier::reply(ctx, notice).await {
                tracing::warn!("could not send the Lavalink rescue notice: {e}");
            }
            Some(ready)
        },
        Err(reason) => {
            tracing::warn!("Lavalink could not take {url} either: {reason}");
            None
        },
    }
}

/// Takes a query and returns a track that is ready to be played, along with relevant metadata.
pub async fn ready_query(
    ctx: CrackContext<'_>,
    query_type: QueryType,
) -> Result<TrackReadyData, CrackedError> {
    let user_id = Some(ctx.author().id);
    let qt = NewQueryType(query_type);
    let (source, metadata_vec): (PlaySource, Vec<NewAuxMetadata>) =
        qt.get_track_source_and_metadata(None).await?;
    let metadata = match metadata_vec.first() {
        Some(x) => x.clone(),
        None => {
            return Err(CrackedError::Other("metadata.first() failed"));
        },
    };

    let username = match user_id {
        Some(x) => ctx.user_id_to_username_or_default(x).await,
        None => "(none)".to_string(),
    };

    Ok(TrackReadyData {
        source,
        metadata,
        user_id,
        username: Some(username),
    })
}

/// The longest label a pending entry shows.
pub const LABEL_MAX: usize = 80;

/// `s` as a label: at most [`LABEL_MAX`] characters, the cut marked with `…`.
#[must_use]
pub fn truncate_label(s: &str) -> String {
    if s.chars().count() <= LABEL_MAX {
        return s.to_owned();
    }
    s.chars()
        .take(LABEL_MAX - 1)
        .chain(std::iter::once('…'))
        .collect()
}

/// What a pending entry is called while its track resolves: the link, the
/// keywords or the file name, cut to [`LABEL_MAX`].
#[must_use]
pub fn label_of(query: &QueryType) -> String {
    let raw = match query {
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
    };
    truncate_label(&raw)
}

/// What a `/play` learned while its track resolved, for the reply and the
/// shop's refund.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PlayTrace {
    /// The entry this command reserved and where it asked it to go.
    pub queued: Option<(uuid::Uuid, Place)>,
    /// The reserved place was removed before the track loaded.
    pub removed: bool,
    /// What a list load ended with, when this `/play` was a list.
    pub list: Option<ListOutcome>,
}

/// What a list load ended with.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ListOutcome {
    /// Places that were filled with a track.
    pub queued: usize,
    /// Places the list took: one per track.
    pub total: usize,
    /// The labels of the tracks that could not be found, in list order.
    pub missing: Vec<String>,
}

/// How many missing labels the reply names before it says "and M more".
const MISSING_NAMED: usize = 5;

/// The reply for a finished list: how many tracks are queued, and which were
/// not found.
#[must_use]
pub fn list_reply_line(outcome: &ListOutcome) -> String {
    let ListOutcome {
        queued,
        total,
        missing,
    } = outcome;
    if queued == total {
        return match total {
            1 => "Queued 1 track.".to_owned(),
            _ => format!("Queued {total} tracks."),
        };
    }
    if missing.is_empty() {
        // Places removed by hand: nothing to name.
        return format!("Queued {queued} of {total} tracks.");
    }
    let named = missing
        .iter()
        .take(MISSING_NAMED)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let more = missing.len().saturating_sub(MISSING_NAMED);
    let tail = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!("Queued {queued} of {total} tracks. Couldn't find: {named}{tail}")
}

/// How a resolved track ended up in the place that was held for it.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "one value per /play, read once; the entry is `ops::Filled`'s, verbatim"
)]
pub enum PlayedInto {
    /// Queued where the place was.
    Queued(QueueEntry),
    /// The place was removed while the track resolved: nothing was queued.
    Removed,
    /// A game owns playback: the place was given up.
    GameInProgress,
}

/// What a query resolved to, before it becomes a queue entry.
enum Resolution {
    Ready(Box<TrackReadyData>),
    Resolved(Box<ResolvedTrack<'static>>),
}

/// Hold a place in the queue for `query_type`, labelled with it, until the
/// track is known. The lease is held for this and no longer.
///
/// Dropping the reservation unfilled gives the place up.
///
/// # Errors
/// A game owns playback, or the command is not in a guild.
pub async fn reserve_track(
    ctx: CrackContext<'_>,
    query_type: &QueryType,
    at: Place,
) -> Result<Reservation, CrackedError> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // A user queued something, so autoplay's buffered picks -- chosen from
    // what played before -- no longer apply (Ruling 49).
    ctx.data().autoplay_buffer.clear(guild_id);
    let guard = ctx
        .data()
        .lock_queue(guild_id, PlaybackOwner::Free, Actor::from_ctx(&ctx))
        .await?;
    Ok(hold(&guard, ctx.author().id, query_type, at).await)
}

/// The reservation itself, under a lease already held: one pending entry
/// labelled with `query_type`, asked for by `user`.
async fn hold(
    guard: &QueueGuard,
    user: serenity::all::UserId,
    query_type: &QueryType,
    at: Place,
) -> Reservation {
    ops::reserve(guard, Requester::User(user), label_of(query_type), at).await
}

/// Put what a resolve produced into the place `r` holds, or give the place up
/// when it failed. The error is returned as it came.
///
/// Takes the lease itself (as `actor`), so the caller holds none while it
/// resolves.
///
/// # Errors
/// `track` was an error, or the lease was refused for a reason other than a
/// game.
pub async fn settle(
    data: &MusicData,
    actor: Actor,
    r: Reservation,
    track: Result<QueuedTrack, CrackedError>,
) -> Result<PlayedInto, CrackedError> {
    let track = match track {
        Ok(track) => track,
        Err(e) => {
            ops::fail(r).await;
            return Err(e);
        },
    };
    Ok(match ops::fill(data, actor, r, track).await? {
        Filled::Queued(entry) => PlayedInto::Queued(entry),
        Filled::Gone => PlayedInto::Removed,
        Filled::GameInProgress => PlayedInto::GameInProgress,
    })
}

/// A track from the link-first resolver, ready to queue.
fn track_of_ready(ready: TrackReadyData) -> QueuedTrack {
    let TrackReadyData {
        source,
        metadata,
        user_id,
        ..
    } = ready;
    new_track(source, Some(metadata.into()), user_id)
}

/// Resolve for the back of the queue: `ct_client`, then the `ready_query`
/// fallback, then the Lavalink node.
async fn resolve_back(
    ctx: CrackContext<'_>,
    query_type: &QueryType,
) -> Result<Resolution, CrackedError> {
    let user_id = ctx.author().id;
    let source = source_of(query_type);
    let begin = std::time::Instant::now();
    let attempt = ctx.data().ct_client.resolve_track(query_type.clone()).await;
    let fallback = match &attempt {
        Ok(_) => None,
        // 🪤 Say why before falling back. This once matched `e1.into()` as
        // an `Option` -- always `Some`, since `e1` is a boxed error -- and
        // dropped it, so a resolver failing on every play left no trace.
        Err(e1) => {
            tracing::warn!(
                "ct_client could not resolve {query_type:?}, falling back to ready_query: {e1}"
            );
            Some(ready_query(ctx, query_type.clone()).await)
        },
    };
    // Both resolvers failed: the Lavalink node may still play it (a signed-in
    // account, a residential IP). The user keeps the original error otherwise.
    let rescued = match &fallback {
        Some(Err(_)) => rescue_on_lavalink(ctx, query_type).await,
        _ => None,
    };
    if let Some(ready) = rescued {
        crack_metrics::track_resolved(source, ResolveOutcome::Ok, begin.elapsed());
        return Ok(Resolution::Ready(Box::new(ready)));
    }
    // One resolve per user track: the final outcome over both attempts' wall time.
    note_resolve_attempts(source, &attempt, fallback.as_ref(), begin.elapsed());
    match (attempt, fallback) {
        (Ok(resolved), _) => Ok(Resolution::Resolved(Box::new(
            resolved.with_user_id(user_id),
        ))),
        (Err(_), Some(readied)) => Ok(Resolution::Ready(Box::new(readied?))),
        // The fallback runs exactly when the first attempt failed.
        (Err(_), None) => Err(CrackedError::Other("no fallback after a failed resolve")),
    }
}

/// Resolve for the front of the queue: `ready_query` only.
async fn resolve_front(
    ctx: CrackContext<'_>,
    query_type: &QueryType,
) -> Result<Resolution, CrackedError> {
    let begin = std::time::Instant::now();
    let readied = ready_query(ctx, query_type.clone()).await;
    note_resolve(source_of(query_type), &readied, begin.elapsed());
    Ok(Resolution::Ready(Box::new(readied?)))
}

/// Resolve `query_type` and put the track in the place `r` holds.
///
/// The resolve is the slow leg (8-15s cold via `ct_client`, or the
/// `ready_query` fallback) and runs with no lease held: the lease is taken
/// again only for the fill. On an error the place is given up and the error
/// returned.
///
/// # Errors
/// The query could not be resolved, or the track could not be queued.
pub async fn queue_into(
    ctx: CrackContext<'_>,
    query_type: &QueryType,
    r: Reservation,
) -> Result<PlayedInto, CrackedError> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // As when the place was reserved: autoplay may have refilled its buffer
    // while the track resolved.
    ctx.data().autoplay_buffer.clear(guild_id);
    let source = source_of(query_type);
    let resolution = match r.at() {
        Place::Back => resolve_back(ctx, query_type).await,
        Place::Next => resolve_front(ctx, query_type).await,
    };
    // Logged before the fill, and whether or not it succeeds: a play that
    // fell back, or was rescued, is still a play. The send is a non-blocking
    // channel push.
    let queued = match resolution {
        Err(e) => Err(e),
        Ok(Resolution::Ready(ready)) => {
            ctx.send_track_metadata_write_msg(&ready);
            Ok(track_of_ready(*ready))
        },
        Ok(Resolution::Resolved(resolved)) => {
            ctx.send_resolved_metadata_write_msg(&resolved);
            build_track(&resolved, http_utils::get_client_old())
        },
    };
    let played = settle(&ctx.data().music_data(), Actor::from_ctx(&ctx), r, queued).await;
    if let Ok(PlayedInto::Queued(_)) = &played {
        note_started([source], guild_id);
    }
    played
}

/// `/play`'s single track: reserve a place, say so on `reply`, resolve, fill.
/// What happened is left in `trace`.
///
/// # Errors
/// As [`reserve_track`] and [`queue_into`]; a game that owns playback is
/// [`CrackedError::GameInProgress`].
pub async fn reserve_and_resolve(
    ctx: CrackContext<'_>,
    query_type: &QueryType,
    at: Place,
    reply: &poise::ReplyHandle<'_>,
    trace: &mut PlayTrace,
) -> Result<(), CrackedError> {
    let r = reserve_track(ctx, query_type, at).await?;
    let queued = (r.id(), r.at());
    let pending = CrackedMessage::QueuedPending {
        label: label_of(query_type),
    };
    // A lost edit must not cost the user the track.
    if let Err(e) =
        courier::edit_reply_on(&PoiseReplies(ctx), reply, &pending, &RenderCx::now()).await
    {
        tracing::warn!("Failed to show the pending track: {e:?}");
    }
    match queue_into(ctx, query_type, r).await? {
        PlayedInto::Queued(_) => trace.queued = Some(queued),
        PlayedInto::Removed => trace.removed = true,
        PlayedInto::GameInProgress => return Err(CrackedError::GameInProgress),
    }
    Ok(())
}

/// Queue a track at the front of the queue, resolving it first. No reply is
/// edited: for the callers that have none.
///
/// # Errors
/// As [`reserve_and_resolve`].
pub async fn queue_track_front(
    ctx: CrackContext<'_>,
    query_type: &QueryType,
) -> Result<QueueView, CrackedError> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let r = reserve_track(ctx, query_type, Place::Next).await?;
    finish_unshown(queue_into(ctx, query_type, r).await?)?;
    Ok(ctx.data().queue(guild_id).view().await)
}

/// Queue a track at the back of the queue, resolving it first. No reply is
/// edited: for the callers that have none.
///
/// # Errors
/// As [`reserve_and_resolve`].
pub async fn queue_track_back(
    ctx: CrackContext<'_>,
    query_type: &QueryType,
) -> Result<QueueView, CrackedError> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let r = reserve_track(ctx, query_type, Place::Back).await?;
    finish_unshown(queue_into(ctx, query_type, r).await?)?;
    Ok(ctx.data().queue(guild_id).view().await)
}

/// For a caller with nowhere to say it: a game is an error, a place removed
/// meanwhile is just nothing queued.
fn finish_unshown(played: PlayedInto) -> Result<(), CrackedError> {
    match played {
        PlayedInto::GameInProgress => Err(CrackedError::GameInProgress),
        PlayedInto::Queued(_) | PlayedInto::Removed => Ok(()),
    }
}

/// Minimum gap between redraws of the queue message while a list fills.
///
/// Discord rate-limits message edits per channel; redrawing per place on a
/// long playlist would stall the load waiting on 429 backoff.
const REDRAW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// A track's play-log write, held back until its place is filled.
type LogWrite<'a> = Box<dyn FnOnce() + Send + 'a>;

/// The longest one place's lookup may take. Past it the track counts as not
/// found: a lookup that hangs would otherwise hold up every place behind it.
const LIST_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How often a load checks that it still has places to fill while it waits
/// for the next result.
const LIST_TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// What one list load works on: the queries, whose places they fill, and how
/// many lookups may be out at once.
struct ListJob<'a> {
    data: &'a MusicData,
    guild: GuildId,
    actor: Actor,
    owner: Requester,
    queries: Vec<QueryType>,
    /// Lookups in flight; at least 1.
    concurrency: usize,
}

/// Put every query of `job` in the queue at once as loading places of one
/// block, say so on `reply`, then look the queries up `job.concurrency` at a
/// time and settle each place as its result arrives.
///
/// Results are applied in list order (`buffered`, not `buffer_unordered`): the
/// queue plays its first READY entry, so a later track filling first would
/// play the list out of order. A lookup is not started for a place that is no
/// longer pending, and the load ends when none of its places is.
///
/// The lease is held for the reservation only. `resolve` is the lookup of one
/// query (it does its own metrics) and returns the track with the play-log
/// write to run once its place is known to still be wanted; and `redraw` repaints the
/// queue message; neither runs with the lease held.
///
/// Returns what was queued, and why the load stopped early if it did. An empty
/// `queued` with names in `missing` is the error "None of the tracks could be
/// found".
async fn load_list<S, R, Fut, W, D, DFut>(
    sink: &S,
    reply: &S::Handle,
    job: ListJob<'_>,
    resolve: R,
    redraw: D,
) -> (ListOutcome, Result<(), CrackedError>)
where
    S: ReplySink,
    R: Fn(QueryType) -> Fut,
    Fut: std::future::Future<Output = Result<(QueuedTrack, W), CrackedError>>,
    W: FnOnce(),
    D: Fn() -> DFut,
    DFut: std::future::Future<Output = ()>,
{
    let ListJob {
        data,
        guild,
        actor,
        owner,
        queries,
        concurrency,
    } = job;
    let total = queries.len();
    let mut outcome = ListOutcome {
        queued: 0,
        total,
        missing: Vec::new(),
    };
    if queries.is_empty() {
        return (outcome, Err(CrackedError::Other("No tracks to queue")));
    }
    let labels: Vec<String> = queries.iter().map(label_of).collect();
    let guard = match data
        .lock_queue(guild, PlaybackOwner::Free, actor.clone())
        .await
    {
        Ok(guard) => guard,
        Err(e) => return (outcome, Err(e)),
    };
    // One block for the whole list; each place stops loading as it is given up
    // or filled, and the block when the last of them is.
    let reservations = ops::reserve_many(
        &guard,
        owner,
        truncate_label(&format!("{total} tracks")),
        labels.clone(),
    )
    .await;
    drop(guard);

    // The whole list is in the queue and its order settled: say so now.
    let said = ListOutcome {
        queued: total,
        total,
        missing: Vec::new(),
    };
    let line = CrackedMessage::Other(list_reply_line(&said));
    if let Err(e) = courier::edit_reply_on(sink, reply, &line, &RenderCx::now()).await {
        // A lost edit must not cost the user the list.
        tracing::warn!("Failed to say the list is queued: {e:?}");
    }
    redraw().await;

    let queue = data.queues.get(guild);
    let ids: Vec<uuid::Uuid> = reservations.iter().map(Reservation::id).collect();
    let mut failure: Option<CrackedError> = None;
    let mut last_redraw = std::time::Instant::now();
    let mut handled = 0usize;
    {
        // A place is worth a lookup only while it is pending in the queue this
        // load reserved in: `/leave` discards the queue, and the orphan keeps
        // its places pending.
        let live = |id: uuid::Uuid| {
            data.queues
                .existing(guild)
                .is_some_and(|now| std::sync::Arc::ptr_eq(&now, &queue))
                && queue.is_pending(id)
        };
        let (live, resolve) = (&live, &resolve);
        let mut results = futures::stream::iter(queries.into_iter().zip(labels).zip(reservations))
            .map(|((query, label), r)| async move {
                let source = source_of(&query);
                // Gone while it waited its turn: no lookup for it.
                let result = if live(r.id()) {
                    Some(
                        tokio::time::timeout(LIST_LOOKUP_TIMEOUT, resolve(query))
                            .await
                            .unwrap_or(Err(CrackedError::Other("The lookup timed out"))),
                    )
                } else {
                    None
                };
                (label, source, r, result)
            })
            .buffered(concurrency.max(1));
        loop {
            // A tick, so a head lookup that never returns cannot keep a load
            // alive whose places are all gone.
            let next = match tokio::time::timeout(LIST_TICK, results.next()).await {
                Ok(next) => next,
                Err(_) => {
                    if ids[handled..].iter().any(|id| live(*id)) {
                        continue;
                    }
                    break;
                },
            };
            let Some((label, source, r, result)) = next else {
                break;
            };
            handled += 1;
            // A place removed while its lookup ran is neither queued nor
            // missing, and its play is not logged.
            if let Some(result) = result.filter(|_| live(r.id())) {
                match result {
                    Ok((track, log)) => {
                        log();
                        match settle(data, actor.clone(), r, Ok(track)).await {
                            Ok(PlayedInto::Queued(_)) => {
                                outcome.queued += 1;
                                note_started([source], guild);
                            },
                            Ok(PlayedInto::Removed) => {},
                            Ok(PlayedInto::GameInProgress) => {
                                failure = Some(CrackedError::GameInProgress);
                                break;
                            },
                            Err(e) => {
                                failure = Some(e);
                                break;
                            },
                        }
                    },
                    // The lookup failed or ran out of time: the place is given up.
                    Err(e) => {
                        let _ = settle(data, actor.clone(), r, Err(e)).await;
                        outcome.missing.push(label);
                    },
                }
                if last_redraw.elapsed() >= REDRAW_INTERVAL {
                    last_redraw = std::time::Instant::now();
                    redraw().await;
                }
            }
            // Dropping `results` gives up every place still held and cancels
            // the lookups in flight.
            if !ids[handled..].iter().any(|id| live(*id)) {
                break;
            }
        }
    }
    redraw().await;
    if failure.is_none() && outcome.queued == 0 && !outcome.missing.is_empty() {
        failure = Some(CrackedError::Other("None of the tracks could be found"));
    }
    (outcome, failure.map_or(Ok(()), Err))
}

/// Record a list load's end in `trace`, as the reply and the shop's refund
/// read it. A list whose every place was removed by hand counts as removed.
fn end_list(
    trace: &mut PlayTrace,
    outcome: ListOutcome,
    result: Result<(), CrackedError>,
) -> Result<(), Error> {
    if result.is_ok() && outcome.queued == 0 {
        trace.removed = true;
    }
    trace.list = Some(outcome);
    result.map_err(Into::into)
}

/// Repaint the queue message from the queue as it is now.
async fn redraw_queue(ctx: CrackContext<'_>, guild_id: GuildId) {
    let snapshot = ctx.data().queue(guild_id).entries();
    update_queue_messages(
        &crate::messaging::transport::DiscordTransport::of(ctx.serenity_context()),
        ctx.data(),
        &snapshot,
        guild_id,
    )
    .await;
}

/// Queue a list of keywords to be played from the end of the queue.
///
/// Every track takes its place in the queue at once, labelled with its query;
/// the lookups then run a few at a time and fill the places in list order. See
/// [`load_list`]. What happened is left in `trace`.
pub async fn queue_keyword_list_back(
    ctx: CrackContext<'_>,
    queries: Vec<QueryType>,
    reply: &poise::ReplyHandle<'_>,
    trace: &mut PlayTrace,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // A user queued something, so autoplay's buffered picks -- chosen from
    // what played before -- no longer apply (Ruling 49).
    ctx.data().autoplay_buffer.clear(guild_id);
    let job = ListJob {
        data: &ctx.data().music_data(),
        guild: guild_id,
        actor: Actor::from_ctx(&ctx),
        owner: Requester::User(ctx.author().id),
        queries,
        concurrency: ctx.data().bot_settings.get_resolve_concurrency(),
    };
    let (outcome, result) = load_list(
        &PoiseReplies(ctx),
        reply,
        job,
        |query| async move {
            // As when a single track resolves: autoplay may have refilled its
            // buffer meanwhile.
            ctx.data().autoplay_buffer.clear(guild_id);
            // The single track's resolve: `ct_client`, then `ready_query`,
            // then the node; one metric per track. Its play-log write waits
            // until the place is known to still be wanted.
            let queued: (QueuedTrack, LogWrite<'_>) = match resolve_back(ctx, &query).await? {
                Resolution::Ready(ready) => {
                    let TrackReadyData {
                        source,
                        metadata,
                        user_id,
                        username,
                    } = *ready;
                    let NewAuxMetadata(aux) = metadata.clone();
                    let track = new_track(source, Some(metadata.into()), user_id);
                    // What `send_track_metadata_write_msg` sends.
                    (
                        track,
                        Box::new(move || ctx.queue_metadata_write(aux, user_id, username)),
                    )
                },
                Resolution::Resolved(resolved) => {
                    let track = build_track(&resolved, http_utils::get_client_old())?;
                    (
                        track,
                        Box::new(move || ctx.send_resolved_metadata_write_msg(&resolved)),
                    )
                },
            };
            Ok(queued)
        },
        || redraw_queue(ctx, guild_id),
    )
    .await;
    end_list(trace, outcome, result)
}

/// Queue an already-resolved list of tracks to the back of the queue.
///
/// Used for playlists, where every entry's metadata came back with the
/// playlist fetch itself and no per-track lookup is needed. All of them go in
/// at once, as one block. What happened is left in `trace`.
pub async fn queue_resolved_list_back(
    ctx: CrackContext<'_>,
    tracks: Vec<ResolvedTrack<'static>>,
    label: &str,
    reply: &poise::ReplyHandle<'_>,
    trace: &mut PlayTrace,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // A user queued something, so autoplay's buffered picks -- chosen from
    // what played before -- no longer apply (Ruling 49).
    ctx.data().autoplay_buffer.clear(guild_id);
    let user_id = ctx.author().id;
    let client = http_utils::get_client_old().clone();

    let tracks = tracks
        .into_iter()
        .map(|t| t.with_user_id(user_id))
        .collect::<Vec<_>>();
    if tracks.is_empty() {
        return Err(CrackedError::Other("Playlist resolved to no playable tracks").into());
    }
    let total = tracks.len();

    ctx.send_resolved_metadata_write_msgs(&tracks);

    // One block for the whole playlist; it stops loading when this ends, on
    // any path out.
    let mut load = ListLoad::new(ctx.data().queue(guild_id), truncate_label(label));
    // Hold the guard across the enqueue AND the snapshot read right after it,
    // closing the window a concurrent command's insert could otherwise land
    // in. Neither `build_track` nor the enqueue itself does I/O (tracks here
    // are already resolved), so this is never held across a slow operation.
    // See #333.
    let guard = ctx
        .data()
        .lock_queue(guild_id, PlaybackOwner::Free, Actor::from_ctx(&ctx))
        .await?;
    let inserted = load.add(&guard, tracks, client).await?;
    let queued = inserted.count();
    note_started(std::iter::repeat_n(Source::Youtube, queued), guild_id);
    let snapshot = ctx.data().queue(guild_id).entries();
    drop(guard);
    update_queue_messages(
        &crate::messaging::transport::DiscordTransport::of(ctx.serenity_context()),
        ctx.data(),
        &snapshot,
        guild_id,
    )
    .await;

    let outcome = ListOutcome {
        queued,
        total,
        missing: Vec::new(),
    };
    let line = CrackedMessage::Other(list_reply_line(&outcome));
    if let Err(e) = courier::edit_reply_on(&PoiseReplies(ctx), reply, &line, &RenderCx::now()).await
    {
        tracing::warn!("Failed to say the list is queued: {e:?}");
    }
    end_list(trace, outcome, Ok(()))
}

/// Enqueue already-resolved tracks and return a snapshot of the queue taken
/// right after, while `guard` is still held -- closing the window a
/// concurrent command's insert could otherwise land in between the enqueue
/// and the snapshot. See #333.
///
/// Deliberately takes already-resolved tracks rather than doing the
/// `resolve_track_many` itself: resolution is the slow leg, and a caller must
/// do it before acquiring `guard`, not while holding it. [`queue_query_list_offset`]'s
/// low-queue branch is the only caller, and it resolves before reaching here.
///
/// Deliberately does NOT call `update_queue_messages` itself: that is a
/// Discord HTTP round trip, and `guard` -- borrowed here, owned by the caller
/// -- must be dropped before it, not held across it (`lease.rs`: "held for
/// milliseconds ... do not hold one across a slow operation"). Callers drop
/// their guard, then redraw with the returned snapshot.
async fn enqueue_resolved_and_snapshot(
    guard: &QueueGuard,
    ctx: CrackContext<'_>,
    resolved: Vec<ResolvedTrack<'static>>,
) -> Result<Vec<QueueEntry>, CrackedError> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    debug_assert_eq!(
        guard.guild_id(),
        guild_id,
        "QueueGuard is for another guild"
    );
    enqueue_resolved_tracks_back(guard, resolved, http_utils::get_client_old().clone()).await?;
    // The whole queue, not what this call added -- `update_queue_messages`
    // redraws the whole queue message. See #333.
    Ok(ctx.data().queue(guild_id).entries())
}

/// Queue a list of queries to be played with a given offset.
/// N.B. The offset must be 0 < offset < queue.len() + 1
///
/// Resolves first (the slow leg -- worse than the usual 8-15s here, since a
/// big playlist batches through `RESOLVE_CONCURRENCY` lookups at a time), then
/// acquires a [`QueueGuard`] and reads *and* acts on the queue length under
/// that one guard, so the length cannot go stale between the check and the
/// insert -- it used to be read before resolving and acted on afterward,
/// against whatever the queue had become in between.
pub async fn queue_query_list_offset(
    ctx: CrackContext<'_>,
    queries: Vec<QueryType>,
    offset: usize,
    _search_msg: &mut Message,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // A user queued something, so autoplay's buffered picks -- chosen from
    // what played before -- no longer apply (Ruling 49).
    ctx.data().autoplay_buffer.clear(guild_id);
    let user_id = ctx.author().id;

    // Resolved concurrently; this was a serial round trip per track. Runs
    // before the guard is taken -- see the doc comment above.
    let (sources, tracks) = resolve_many_noted(&ctx.data().ct_client, queries).await?;

    // 🪤 Sent HERE, once, rather than inside the two branches below. This
    // function splits into a low-queue path (`enqueue_resolved_and_snapshot`)
    // and a bulk loop; a send placed in either one silently misses the other,
    // which is the shape of the bug this whole fix exists to close.
    ctx.send_resolved_metadata_write_msgs(&tracks);

    let guard = ctx
        .data()
        .lock_queue(guild_id, PlaybackOwner::Free, Actor::from_ctx(&ctx))
        .await?;
    let queue_size = ctx.data().queue(guild_id).len();

    if queue_size <= 1 {
        let resolved = tracks
            .into_iter()
            .map(|t| t.with_user_id(user_id))
            .collect::<Vec<_>>();
        let snapshot = enqueue_resolved_and_snapshot(&guard, ctx, resolved).await?;
        note_started(sources, guild_id);
        drop(guard);
        update_queue_messages(
            &crate::messaging::transport::DiscordTransport::of(ctx.serenity_context()),
            ctx.data(),
            &snapshot,
            guild_id,
        )
        .await;
        return Ok(());
    }

    verify(
        offset > 0 && offset <= queue_size + 1,
        CrackedError::NotInRange("index", offset as isize, 1, queue_size as isize),
    )?;

    let client = http_utils::get_client_old().clone();
    let inserted = enqueue_resolved_tracks_at(&guard, tracks, client, offset).await;
    note_started(sources.iter().copied().take(inserted.count()), guild_id);
    let cur_q = ctx.data().queue(guild_id).entries();
    drop(guard);

    update_queue_messages(
        &crate::messaging::transport::DiscordTransport::of(ctx.serenity_context()),
        ctx.data(),
        &cur_q,
        guild_id,
    )
    .await;

    Ok(())
}

#[cfg(test)]
mod play_history_wiring_tests {
    //! Regression guard for #486, REWRITTEN after the first version of it
    //! passed while the bug was still live.
    //!
    //! v0.9.3 wired the three single-track call sites and this test asserted
    //! exactly those three. It was green, and a Spotify playlist still wrote
    //! nothing -- because the LIST paths (`queue_query_list_offset`,
    //! `queue_keyword_list_back`, `queue_resolved_list_back`) had no metadata
    //! write at all and the test never knew to look for one.
    //!
    //! 🔑 **A source scan is only ever as good as the set it enumerates.** The
    //! first version hard-coded a count of call sites, so it encoded the
    //! author's survey rather than the property. This version pins the whole
    //! enqueue SURFACE: every public enqueue entry point is listed with what it
    //! is expected to do, and a function added, renamed or removed fails the
    //! test until someone states which case it is. That is the only shape that
    //! could have caught the playlist gap.

    /// The non-test part of `queue.rs` and `queue_logged.rs`, one after the other.
    ///
    /// 🪤 Stops at the first `#[cfg(test)]` of each file. This module names the very
    /// functions and senders it counts, so scanning the whole file would match
    /// its own text and pass no matter what the real code did.
    fn production_source() -> String {
        [
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../crack-music/src/music/queue.rs"
            ),
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/music/queue_logged.rs"),
        ]
        .iter()
        .map(|path| {
            let src = std::fs::read_to_string(path).expect("readable");
            let end = src
                .find("#[cfg(test)]")
                .expect("this file has test modules");
            src[..end].to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
    }

    /// What each public enqueue entry point is expected to do about history.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Expect {
        /// Takes `ctx` and must contain a live metadata-sender call.
        Logs,
        /// Takes `ctx` but enqueues only via the named entry point, which logs.
        Delegates(&'static str),
        /// Takes a `QueueGuard` and NO `ctx`, so it structurally cannot log --
        /// it has no channel to send on. Its ctx-bearing callers do.
        ///
        /// 🪤 There is deliberately NO `Exempt` variant for "takes ctx but
        /// should not log". Nothing needs one today, and its absence is what
        /// forces the conversation: such a path cannot be marked `Primitive`
        /// (that assertion checks for the absence of a ctx) and cannot be
        /// marked `Logs` without actually logging, so it fails the suite until
        /// someone adds the variant along with a written reason.
        Primitive(&'static str),
    }
    use Expect::{Delegates, Logs, Primitive};

    /// THE PINNED SURFACE. Adding a `pub async fn queue_*`/`enqueue_*` without
    /// adding it here fails `the_enqueue_surface_is_exactly_what_we_reviewed`.
    const SURFACE: &[(&str, Expect)] = &[
        ("queue_into", Logs),
        ("queue_track_front", Delegates("queue_into")),
        ("queue_track_back", Delegates("queue_into")),
        ("queue_resolved_list_back", Logs),
        ("queue_query_list_offset", Logs),
        ("queue_keyword_list_back", Logs),
        (
            "queue_track_ready_front",
            Primitive("no production caller: /play reserves and fills instead"),
        ),
        (
            "queue_resolved_track_back",
            Primitive("no production caller: /play reserves and fills instead"),
        ),
        (
            "enqueue_resolved_tracks_back",
            Primitive("callers: ops::add (which sends its own play-log message)"),
        ),
        (
            "enqueue_resolved_tracks_into",
            Primitive("callers: queue_resolved_list_back, via ListLoad"),
        ),
        (
            "enqueue_resolved_tracks_at",
            Primitive("caller: queue_query_list_offset"),
        ),
        (
            "enqueue_saved_runs",
            Primitive("caller: resume::restore, a resumed queue is not a new play"),
        ),
        (
            "enqueue_resolved_track_next",
            Primitive("caller: ops::add, which sends its own play-log message"),
        ),
        (
            "enqueue_playing_back",
            Primitive("caller: gp.rs, which keeps submissions out of history before the reveal"),
        ),
        (
            "enqueue_input_back",
            Primitive(
                "caller: track_end.rs autoplay. ⚠️ KNOWN GAP: an autoplayed track \
                 is not logged. Autoplay is live again through crack-musicreco \
                 (off by default, session-only); whether autoplayed plays belong \
                 in play history is still undecided.",
            ),
        ),
    ];

    /// Any call that puts metadata on the db worker channel.
    const SENDERS: &[&str] = &[
        "send_track_metadata_write_msg(",
        "send_resolved_metadata_write_msg(",
        "send_resolved_metadata_write_msgs(",
    ];

    /// Every `pub async fn` in the production source whose name enqueues.
    fn declared_entry_points(src: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in src.lines() {
            let line = line.trim_start();
            let Some(rest) = line.strip_prefix("pub async fn ") else {
                continue;
            };
            let Some(name) = rest.split('(').next() else {
                continue;
            };
            if name.starts_with("queue_") || name.starts_with("enqueue_") {
                out.push(name.to_owned());
            }
        }
        out
    }

    /// A function's body: its signature line through to the next `pub async fn`.
    fn body_of<'a>(src: &'a str, name: &str) -> &'a str {
        let sig = format!("pub async fn {name}(");
        let start = src.find(&sig).unwrap_or_else(|| panic!("{name} not found"));
        let after = &src[start + sig.len()..];
        match after.find("\npub async fn ") {
            Some(end) => &after[..end],
            None => after,
        }
    }

    fn has_live_sender(body: &str) -> bool {
        body.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .any(|l| SENDERS.iter().any(|s| l.contains(s)))
    }

    #[test]
    fn every_queue_entry_point_is_in_one_of_the_two_files() {
        let src = production_source();
        for (name, _) in SURFACE {
            assert!(
                src.contains(&format!("fn {name}")),
                "{name} is in SURFACE but defined in neither queue.rs nor queue_logged.rs"
            );
        }
    }

    #[test]
    fn the_enqueue_surface_is_exactly_what_we_reviewed() {
        let src = production_source();
        let mut found = declared_entry_points(&src);
        found.sort();
        let mut pinned: Vec<String> = SURFACE.iter().map(|(n, _)| (*n).to_owned()).collect();
        pinned.sort();

        assert_eq!(
            found, pinned,
            "the set of public enqueue entry points changed. Add the new one to \
             SURFACE with Logs / DelegatesTo / Exempt -- an unreviewed enqueue \
             path is exactly how playlists went unlogged through v0.9.3 while \
             this test was green."
        );
    }

    #[test]
    fn every_logging_entry_point_actually_sends() {
        let src = production_source();
        let mut missing = Vec::new();
        for (name, expect) in SURFACE {
            if *expect != Logs {
                continue;
            }
            if !has_live_sender(body_of(&src, name)) {
                missing.push(*name);
            }
        }
        assert!(
            missing.is_empty(),
            "these enqueue paths are marked Logs but contain no live metadata \
             sender, so plays through them vanish silently -- no error, no log \
             line, just an empty play_log: {missing:#?}"
        );
    }

    #[test]
    fn delegation_targets_exist_and_log() {
        let src = production_source();
        for (name, expect) in SURFACE {
            let Delegates(target) = expect else { continue };
            let entry = SURFACE
                .iter()
                .find(|(n, _)| n == target)
                .unwrap_or_else(|| panic!("{name} delegates to unknown {target}"));
            assert_eq!(
                entry.1, Logs,
                "{name} delegates to {target}, which is not marked Logs -- a \
                 delegation chain has to end somewhere that writes"
            );
            assert!(
                body_of(&src, name).contains(target),
                "{name} is marked as delegating to {target} but does not call it"
            );
        }
    }

    /// Ruling 49: every entry point a user queues through clears autoplay's
    /// buffer, so the next autoplay pick is seeded from what they chose rather
    /// than from a list made for an earlier track. `Logs` is exactly the set
    /// with a user behind it; autoplay's own path is a `Primitive` and must not
    /// clear what it is draining.
    #[test]
    fn every_user_entry_point_clears_the_autoplay_buffer() {
        let src = production_source();
        let missing: Vec<&str> = SURFACE
            .iter()
            .filter(|(_, expect)| *expect == Logs)
            .map(|(name, _)| *name)
            .filter(|name| {
                !body_of(&src, name)
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .any(|l| l.contains("autoplay_buffer.clear("))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "these enqueue paths have a user behind them but leave autoplay's \
             buffer alone, so autoplay would carry on from a stale list: {missing:#?}"
        );
    }

    /// A `Primitive` is only safe to leave unlogged because it has no `ctx` --
    /// it physically cannot reach the db channel, so responsibility sits with
    /// its caller. If one ever gains a `ctx`, that reasoning evaporates and
    /// this test says so.
    #[test]
    fn primitives_really_have_no_context_to_log_with() {
        let src = production_source();
        for (name, expect) in SURFACE {
            let Primitive(note) = expect else { continue };
            let sig_end = body_of(&src, name)
                .find(')')
                .expect("a signature has a closing paren");
            let params = &body_of(&src, name)[..sig_end];
            assert!(
                !params.contains("ctx: CrackContext"),
                "{name} is marked Primitive ({note}) but now takes a CrackContext -- \
                 it can reach the db channel, so it must either log or be \
                 re-marked Exempt with a reason"
            );
        }
    }
}

#[cfg(test)]
mod metrics_tests {
    use super::*;
    use crack_metrics::{names, testing::capture};
    use crack_types::Attachment;

    fn attachment() -> Attachment {
        serde_json::from_str(
            r#"{"id":"1","filename":"a.mp3","size":1,"url":"https://cdn.discordapp.com/a.mp3","proxy_url":"https://media.discordapp.net/a.mp3"}"#,
        )
        .expect("a minimal attachment")
    }

    #[test]
    fn source_of_each_query_kind() {
        assert_eq!(source_of(&QueryType::Keywords("x".into())), Source::Youtube);
        assert_eq!(
            source_of(&QueryType::VideoLink(
                "https://www.youtube.com/watch?v=abc".into()
            )),
            Source::Youtube
        );
        assert_eq!(
            source_of(&QueryType::VideoLink("https://soundcloud.com/a/b".into())),
            Source::Soundcloud
        );
        // What a Spotify link becomes: searched and played on YouTube.
        assert_eq!(
            source_of(&QueryType::KeywordList(vec![
                "a - b".into(),
                "c - d".into()
            ])),
            Source::Youtube
        );
        assert_eq!(source_of(&QueryType::File(attachment())), Source::File);
        assert_eq!(
            source_of(&QueryType::YoutubeSearch("q".into())),
            Source::Youtube
        );
        assert_eq!(
            source_of(&QueryType::PlaylistLink(
                "https://www.youtube.com/playlist?list=PL1".into()
            )),
            Source::Youtube
        );
        assert_eq!(source_of(&QueryType::None), Source::Other);
        assert_eq!(source_of_url("https://example.org/a.mp3"), Source::Other);
        assert_eq!(source_of_url("not a url"), Source::Other);
    }

    #[test]
    fn a_failed_resolve_records_resolve_error_and_reason() {
        let failed: Result<(), String> = Err("no results found for 'ytsearch1:x'".into());
        let ((), c) = capture(|| {
            note_resolve(
                Source::Youtube,
                &failed,
                std::time::Duration::from_millis(40),
            );
        });
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "error")]
            ),
            Some(1)
        );
        assert_eq!(
            c.counter(
                names::TRACK_FAILURES,
                &[("source", "youtube"), ("reason", "no_results")]
            ),
            Some(1)
        );
        assert_eq!(
            c.histogram(names::TRACK_RESOLVE_DURATION, &[("source", "youtube")]),
            vec![0.04]
        );
    }

    fn attempts(
        first: Result<u8, &str>,
        fallback: Option<Result<u8, &str>>,
    ) -> crack_metrics::testing::Captured {
        let ((), c) = capture(|| {
            note_resolve_attempts(
                Source::Youtube,
                &first,
                fallback.as_ref(),
                std::time::Duration::from_millis(300),
            );
        });
        c
    }

    #[test]
    fn a_recovered_fallback_records_one_ok_resolve_and_no_failure() {
        let c = attempts(Err("operation timed out"), Some(Ok(1)));
        let ok = [("source", "youtube"), ("outcome", "ok")];
        assert_eq!(c.counter(names::TRACK_RESOLVES, &ok), Some(1));
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "error")]
            ),
            None
        );
        assert!(c.series().iter().all(|(n, _)| n != names::TRACK_FAILURES));
        assert_eq!(
            c.histogram(names::TRACK_RESOLVE_DURATION, &[("source", "youtube")]),
            vec![0.3]
        );
    }

    #[test]
    fn a_failed_fallback_records_one_error_with_the_fallbacks_reason() {
        let c = attempts(
            Err("operation timed out"),
            Some(Err("no results found for 'x'")),
        );
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "error")]
            ),
            Some(1)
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
        assert_eq!(
            c.histogram(names::TRACK_RESOLVE_DURATION, &[("source", "youtube")])
                .len(),
            1
        );
    }

    #[test]
    fn a_first_attempt_that_works_records_one_ok_resolve() {
        let c = attempts(Ok(1), None);
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "ok")]
            ),
            Some(1)
        );
        assert!(c.series().iter().all(|(n, _)| n != names::TRACK_FAILURES));
    }

    #[test]
    fn a_good_resolve_records_ok_and_no_failure_series() {
        let good: Result<u8, String> = Ok(1);
        let ((), c) = capture(|| {
            note_resolve(Source::Youtube, &good, std::time::Duration::from_millis(5));
        });
        assert_eq!(
            c.counter(
                names::TRACK_RESOLVES,
                &[("source", "youtube"), ("outcome", "ok")]
            ),
            Some(1)
        );
        assert!(c.series().iter().all(|(n, _)| n != names::TRACK_FAILURES));
    }
}

#[cfg(test)]
mod lavalink_rescue_tests {
    use super::*;

    #[test]
    fn only_a_youtube_video_link_goes_to_the_node() {
        let yt = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        assert_eq!(
            lavalink_link(&QueryType::VideoLink(yt.to_owned())),
            Some(yt)
        );
        let short = "https://youtu.be/dQw4w9WgXcQ";
        assert_eq!(
            lavalink_link(&QueryType::VideoLink(short.to_owned())),
            Some(short)
        );
        for other in [
            QueryType::VideoLink("https://soundcloud.com/a/b".to_owned()),
            QueryType::VideoLink("https://cdn.discordapp.com/a.mp3".to_owned()),
            QueryType::Keywords("never gonna".to_owned()),
            QueryType::YoutubeSearch("never gonna".to_owned()),
            QueryType::PlaylistLink("https://www.youtube.com/playlist?list=PL1".to_owned()),
            QueryType::None,
        ] {
            assert_eq!(lavalink_link(&other), None, "{other:?}");
        }
    }

    #[test]
    fn the_rescue_notice_carries_the_donation_link_when_one_is_set() {
        let with = rescue_notice(Some(" https://example.test/donate "));
        assert!(with.starts_with("YouTube blocked your link"), "{with}");
        assert!(
            with.ends_with("here: <https://example.test/donate>"),
            "{with}"
        );
        for none in [None, Some(""), Some("  ")] {
            let without = rescue_notice(none);
            assert!(without.ends_with("altar of free music."), "{without}");
            assert!(!without.contains("here"), "{without}");
        }
    }
}

#[cfg(test)]
mod reserve_tests {
    //! The reserve-then-fill half of `/play`, over a queue with no Discord:
    //! what a listener sees while the track resolves, and what is left when
    //! it does not.
    use super::*;
    use crate::commands::music::doplay::{queued_outcome, PlayOutcome};
    use crack_music::music::ops::test_support::{test_music_data, titled, GUILD};
    use serenity::all::UserId;

    const USER: UserId = UserId::new(9);

    fn actor() -> Actor {
        Actor::web(USER, "test")
    }

    async fn lease(data: &MusicData) -> QueueGuard {
        data.lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .expect("no game owns playback")
    }

    fn resolved(title: &str) -> QueuedTrack {
        new_track(
            PlaySource::url(format!("https://example.invalid/{title}")),
            Some(titled(title)),
            Some(USER),
        )
    }

    #[tokio::test]
    async fn a_reserved_track_shows_in_the_queue_before_it_resolves() {
        let data = test_music_data();
        let query = QueryType::Keywords("some obscure song".to_owned());
        let guard = lease(&data).await;
        let r = hold(&guard, USER, &query, Place::Back).await;
        drop(guard);
        let view = data.queues.get(GUILD).view().await;
        assert_eq!(view.entries.len(), 1);
        let entry = &view.entries[0];
        assert!(entry.pending, "the place is held, not yet a track");
        assert_eq!(entry.id, r.id());
        assert_eq!(entry.title(), Some("some obscure song"));
        assert_eq!(entry.requester, Some(Requester::User(USER)));
    }

    #[test]
    fn the_label_is_truncated_to_80() {
        let long = "x".repeat(200);
        let label = truncate_label(&long);
        assert_eq!(label.chars().count(), LABEL_MAX);
        assert_eq!(LABEL_MAX, 80);
        assert!(label.ends_with('…'));
        // Exactly 80 is not cut; characters are counted, not bytes.
        let exact = "é".repeat(80);
        assert_eq!(truncate_label(&exact), exact);
        assert_eq!(label_of(&QueryType::Keywords(long.clone())), label);
        assert_eq!(
            label_of(&QueryType::VideoLink("https://youtu.be/abc".into())),
            "https://youtu.be/abc"
        );
    }

    #[tokio::test]
    async fn a_failed_resolve_leaves_no_entry() {
        let data = test_music_data();
        let guard = lease(&data).await;
        let r = hold(&guard, USER, &QueryType::Keywords("k".into()), Place::Back).await;
        drop(guard);
        let failed = settle(&data, actor(), r, Err(CrackedError::Other("no luck"))).await;
        assert_eq!(
            failed.unwrap_err().to_string(),
            "no luck",
            "the original error"
        );
        assert!(data.queues.get(GUILD).view().await.entries.is_empty());
    }

    #[tokio::test]
    async fn a_resolved_track_fills_the_place_it_held() {
        let data = test_music_data();
        let guard = lease(&data).await;
        let first = hold(&guard, USER, &QueryType::Keywords("a".into()), Place::Back).await;
        let second = hold(&guard, USER, &QueryType::Keywords("b".into()), Place::Back).await;
        let (first_id, second_id) = (first.id(), second.id());
        drop(guard);
        // The second resolves first. It keeps its id, and being the only
        // ready entry it plays; the first stays in line, still pending.
        let played = settle(&data, actor(), second, Ok(resolved("B"))).await;
        let Ok(PlayedInto::Queued(entry)) = played else {
            panic!("expected a fill: {played:?}");
        };
        assert_eq!(entry.id, second_id);
        let view = data.queues.get(GUILD).view().await;
        let state: Vec<_> = view.entries.iter().map(|e| (e.id, e.pending)).collect();
        assert_eq!(state, [(second_id, false), (first_id, true)]);
    }

    /// A paid play whose place was removed while it resolved queued nothing:
    /// the shop refunds.
    #[tokio::test]
    async fn a_track_removed_while_pending_was_never_queued() {
        let data = test_music_data();
        let before = data.queues.get(GUILD).view().await.ids();
        let guard = lease(&data).await;
        let r = hold(&guard, USER, &QueryType::Keywords("k".into()), Place::Back).await;
        let id = r.id();
        // While it resolves the reservation is in the queue, which counts.
        drop(guard);
        let during = data.queues.get(GUILD).view().await.ids();
        assert_eq!(queued_outcome(&before, &during), PlayOutcome::Queued);
        let guard = lease(&data).await;
        assert!(crack_music::music::queue::remove_by_id(&guard, id).await);
        drop(guard);
        let played = settle(&data, actor(), r, Ok(resolved("k"))).await;
        assert!(matches!(played, Ok(PlayedInto::Removed)), "{played:?}");
        let after = data.queues.get(GUILD).view().await.ids();
        assert!(after.is_empty(), "what was resolved is dropped");
        assert_eq!(queued_outcome(&before, &after), PlayOutcome::NothingQueued);
    }
}

#[cfg(test)]
mod list_tests {
    //! The list loader over a queue with no Discord and a scripted resolver:
    //! what the queue and the reply show while lookups are out, and what is
    //! left when they land in the wrong order, fail, or are cut off.
    use super::*;
    use crate::messaging::test_support::{FakeReplies, ReplyOp};
    use crack_music::music::ops::test_support::{fake_player, test_music_data, titled, GUILD};
    use crack_music::music::player::FakeCall;
    use serenity::all::UserId;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;
    use uuid::Uuid;

    const USER: UserId = UserId::new(9);

    fn actor() -> Actor {
        Actor::web(USER, "test")
    }

    fn queries(n: usize) -> Vec<QueryType> {
        (0..n)
            .map(|i| QueryType::Keywords(format!("q{i}")))
            .collect()
    }

    fn track(title: &str) -> QueuedTrack {
        new_track(
            PlaySource::url(format!("https://example.invalid/{title}")),
            Some(titled(title)),
            Some(USER),
        )
    }

    /// What the resolver was asked, how long each took and whether it works.
    #[derive(Default)]
    struct Script {
        /// Delay in ms by query text; absent is none.
        delay: Mutex<Vec<(String, u64)>>,
        /// Query texts that fail.
        fail: Mutex<Vec<String>>,
        /// Query texts whose lookup never returns.
        hang: Mutex<Vec<String>>,
        asked: Mutex<Vec<String>>,
        /// Play-log writes that ran.
        logs: AtomicUsize,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    impl Script {
        fn delay(self, q: &str, ms: u64) -> Self {
            self.delay.lock().unwrap().push((q.to_owned(), ms));
            self
        }

        fn failing(self, q: &str) -> Self {
            self.fail.lock().unwrap().push(q.to_owned());
            self
        }

        fn hanging(self, q: &str) -> Self {
            self.hang.lock().unwrap().push(q.to_owned());
            self
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }

        async fn resolve(
            &self,
            query: QueryType,
        ) -> Result<(QueuedTrack, impl FnOnce() + '_), CrackedError> {
            let QueryType::Keywords(text) = query else {
                panic!("a keyword list holds keywords");
            };
            self.asked.lock().unwrap().push(text.clone());
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            if self.hang.lock().unwrap().contains(&text) {
                std::future::pending::<()>().await;
            }
            let ms = self
                .delay
                .lock()
                .unwrap()
                .iter()
                .find(|(q, _)| *q == text)
                .map_or(0, |(_, ms)| *ms);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if self.fail.lock().unwrap().contains(&text) {
                return Err(CrackedError::Other("no luck"));
            }
            Ok((track(&text), || {
                self.logs.fetch_add(1, Ordering::SeqCst);
            }))
        }
    }

    fn job(data: &MusicData, queries: Vec<QueryType>, concurrency: usize) -> ListJob<'_> {
        ListJob {
            data,
            guild: GUILD,
            actor: actor(),
            owner: Requester::User(USER),
            queries,
            concurrency,
        }
    }

    async fn load(
        data: &MusicData,
        replies: &FakeReplies,
        n: usize,
        concurrency: usize,
        script: &Script,
    ) -> (ListOutcome, Result<(), CrackedError>) {
        load_list(
            replies,
            &7,
            job(data, queries(n), concurrency),
            |q| script.resolve(q),
            || async {},
        )
        .await
    }

    fn entries(data: &MusicData) -> Vec<(Uuid, bool)> {
        data.queues
            .get(GUILD)
            .entries()
            .iter()
            .map(|e| (e.id, e.pending))
            .collect()
    }

    fn plays(data: &MusicData) -> Vec<Uuid> {
        fake_player(data)
            .calls()
            .iter()
            .filter_map(|c| match c {
                FakeCall::Play { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_reply_line_names_what_was_missing() {
        let line = |queued, total, missing: &[&str]| {
            list_reply_line(&ListOutcome {
                queued,
                total,
                missing: missing.iter().map(|s| (*s).to_owned()).collect(),
            })
        };
        assert_eq!(line(27, 27, &[]), "Queued 27 tracks.");
        assert_eq!(
            line(25, 27, &["A", "B"]),
            "Queued 25 of 27 tracks. Couldn't find: A, B"
        );
        assert_eq!(
            line(3, 10, &["a", "b", "c", "d", "e", "f", "g"]),
            "Queued 3 of 10 tracks. Couldn't find: a, b, c, d, e and 2 more"
        );
        // Some places were removed by hand: nothing to name.
        assert_eq!(line(25, 27, &[]), "Queued 25 of 27 tracks.");
    }

    #[tokio::test]
    async fn a_list_is_in_the_queue_before_any_lookup_returns() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let seen = Mutex::new(None);
        let script = Script::default();
        let queue = data.queues.get(GUILD);
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(3), 4),
            |q| {
                seen.lock()
                    .unwrap()
                    .get_or_insert_with(|| (queue.entries(), replies.ops()));
                script.resolve(q)
            },
            || async {},
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 3);
        let (during, ops) = seen.into_inner().unwrap().expect("the resolver ran");
        assert_eq!(during.len(), 3);
        assert!(during.iter().all(|e| e.pending));
        assert_eq!(
            ops,
            vec![ReplyOp::EditHandle {
                handle: 7,
                text: "Queued 3 tracks.".to_string(),
            }]
        );
    }

    #[tokio::test]
    async fn places_fill_in_list_order_even_when_a_later_lookup_returns_first() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().delay("q0", 60);
        let (outcome, result) = load(&data, &replies, 3, 4, &script).await;
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 3);
        data.queues.get(GUILD).settled().await;
        let ids: Vec<_> = entries(&data).into_iter().map(|(id, _)| id).collect();
        assert_eq!(plays(&data), vec![ids[0]], "track 1 plays, only it");
    }

    #[tokio::test]
    async fn a_missing_track_gives_up_its_place_and_is_named() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().failing("q0");
        let (outcome, result) = load(&data, &replies, 3, 4, &script).await;
        assert!(result.is_ok());
        assert_eq!(
            outcome,
            ListOutcome {
                queued: 2,
                total: 3,
                missing: vec!["q0".to_owned()],
            }
        );
        let state = entries(&data);
        assert_eq!(state.len(), 2);
        assert!(state.iter().all(|(_, pending)| !pending));
        data.queues.get(GUILD).settled().await;
        assert_eq!(
            plays(&data),
            vec![state[0].0],
            "the list plays from the next"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the queue's own stop, without the ops' Discord surface"
    )]
    async fn no_more_lookups_start_after_stop() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().delay("q1", 40).delay("q3", 40);
        let stopped_at = AtomicUsize::new(usize::MAX);
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(12), 2),
            |q| {
                let script = &script;
                let data = &data;
                let stopped_at = &stopped_at;
                async move {
                    // The third lookup starts once the first place is filled.
                    if script.asked().len() == 2 {
                        let guard = data
                            .lock_queue(GUILD, PlaybackOwner::Free, actor())
                            .await
                            .unwrap();
                        crack_music::music::queue::stop_queue(&guard).await;
                        stopped_at.store(script.asked().len(), Ordering::SeqCst);
                    }
                    script.resolve(q).await
                }
            },
            || async {},
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(outcome.queued <= 2, "{outcome:?}");
        assert!(
            script.asked().len() <= stopped_at.load(Ordering::SeqCst) + 2,
            "asked {:?}",
            script.asked()
        );
        assert!(entries(&data).is_empty(), "nothing is left, pending or not");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_that_never_returns_gives_up_its_place_after_the_limit() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().hanging("q1");
        let (outcome, result) = load(&data, &replies, 3, 4, &script).await;
        assert!(result.is_ok());
        assert_eq!(
            outcome,
            ListOutcome {
                queued: 2,
                total: 3,
                missing: vec!["q1".to_owned()],
            }
        );
        assert!(entries(&data).iter().all(|(_, pending)| !pending));
    }

    #[tokio::test(start_paused = true)]
    async fn a_discarded_queue_ends_the_load() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().delay("q0", 10).delay("q1", 10);
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(12), 2),
            |q| {
                // `/leave`: the queue leaves the map; the loader still holds it.
                data.queues.discard(GUILD);
                script.resolve(q)
            },
            || async {},
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 0);
        assert!(script.asked().len() <= 2, "asked {:?}", script.asked());
    }

    #[tokio::test(start_paused = true)]
    #[expect(
        clippy::disallowed_methods,
        reason = "the queue's own stop, without the ops' Discord surface"
    )]
    async fn the_load_ends_after_stop_though_the_head_lookup_never_returns() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().hanging("q0");
        let load = load_list(
            &replies,
            &7,
            job(&data, queries(4), 4),
            |q| {
                let (script, data) = (&script, &data);
                async move {
                    if matches!(&q, QueryType::Keywords(t) if t == "q1") {
                        let guard = data
                            .lock_queue(GUILD, PlaybackOwner::Free, actor())
                            .await
                            .unwrap();
                        crack_music::music::queue::stop_queue(&guard).await;
                    }
                    script.resolve(q).await
                }
            },
            || async {},
        );
        let (_, result) = tokio::time::timeout(Duration::from_secs(30), load)
            .await
            .expect("the load ends once nothing is pending");
        assert!(result.is_ok(), "{result:?}");
        assert!(entries(&data).is_empty());
    }

    #[tokio::test]
    async fn a_place_removed_while_its_lookup_ran_is_not_missing_and_not_logged() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().failing("q2");
        let queue = data.queues.get(GUILD);
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(3), 4),
            |q| {
                let (script, data, queue) = (&script, &data, &queue);
                async move {
                    // q1 and q2 are removed by hand while they are looked up.
                    let gone = match &q {
                        QueryType::Keywords(t) if t == "q1" || t == "q2" => Some(t.clone()),
                        _ => None,
                    };
                    if let Some(title) = gone {
                        let id = queue
                            .entries()
                            .iter()
                            .find(|e| {
                                e.meta.as_ref().and_then(|m| m.title.as_deref()) == Some(&title)
                            })
                            .expect("the place is in the queue")
                            .id;
                        let guard = data
                            .lock_queue(GUILD, PlaybackOwner::Free, actor())
                            .await
                            .unwrap();
                        assert!(crack_music::music::queue::remove_by_id(&guard, id).await);
                    }
                    script.resolve(q).await
                }
            },
            || async {},
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            outcome,
            ListOutcome {
                queued: 1,
                total: 3,
                missing: vec![],
            }
        );
        assert_eq!(script.logs.load(Ordering::SeqCst), 1, "only q0 was logged");
    }

    #[test]
    fn one_track_is_said_in_the_singular() {
        let one = ListOutcome {
            queued: 1,
            total: 1,
            missing: vec![],
        };
        assert_eq!(list_reply_line(&one), "Queued 1 track.");
    }

    /// The gate itself: a place removed before its turn is not looked up, while
    /// the places around it still are.
    #[tokio::test]
    async fn a_place_removed_before_its_turn_gets_no_lookup() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default();
        let queue = data.queues.get(GUILD);
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(3), 1),
            |q| {
                let (script, data, queue) = (&script, &data, &queue);
                async move {
                    if matches!(&q, QueryType::Keywords(t) if t == "q0") {
                        let id = queue
                            .entries()
                            .iter()
                            .find(|e| {
                                e.meta.as_ref().and_then(|m| m.title.as_deref()) == Some("q1")
                            })
                            .expect("the place is in the queue")
                            .id;
                        let guard = data
                            .lock_queue(GUILD, PlaybackOwner::Free, actor())
                            .await
                            .unwrap();
                        assert!(crack_music::music::queue::remove_by_id(&guard, id).await);
                    }
                    script.resolve(q).await
                }
            },
            || async {},
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 2);
        assert_eq!(script.asked(), ["q0", "q2"]);
    }

    #[tokio::test]
    async fn never_more_than_the_setting_in_flight() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let mut script = Script::default();
        for i in 0..6 {
            script = script.delay(&format!("q{i}"), 15);
        }
        let (outcome, _) = load(&data, &replies, 6, 2, &script).await;
        assert_eq!(outcome.queued, 6);
        assert_eq!(script.max_in_flight.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn nothing_found_is_an_error() {
        let data = test_music_data();
        let replies = FakeReplies::default();
        let script = Script::default().failing("q0").failing("q1").failing("q2");
        let (outcome, result) = load(&data, &replies, 3, 4, &script).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "None of the tracks could be found"
        );
        assert_eq!(outcome.queued, 0);
        assert_eq!(outcome.missing.len(), 3);
        assert!(entries(&data).is_empty());
    }
}
