//! The queue's entry points that take a poise `Context`: they log what was
//! queued, clear autoplay's buffer and redraw the queue messages. The
//! primitives they call stay in `queue.rs`, which re-exports this file.

use super::queue::{build_track, new_track, ListLoad, QueuedTrack};
use crate::music::from_ctx::ActorFromCtx;
use crate::{
    errors::CrackedError,
    http_utils,
    messaging::{
        courier::{self, PoiseReplies, ReplySink},
        message::CrackedMessage,
        render::RenderCx,
    },
    music::{audit::Actor, PlaybackOwner, QueueGuard},
    poise_ext::ContextExt,
    Context as CrackContext, Error,
};
use crack_metrics::Source;
use crack_music::music::guild_queue::{Place, Reservation};
use crack_music::music::lookup::{source_of, For, Lookup, Via};
use crack_music::music::ops::{self, Filled};
use crack_music::music::resolver::{Job, Kind, RunError};
use crack_music::music::view::{QueueEntry, QueueView, Requester};
use crack_music::music::MusicData;
use crack_testing::ResolvedTrack;
use crack_types::QueryType;
use futures::{stream::FuturesUnordered, StreamExt};
use serenity::all::{GuildId, UserId};
use songbird::input::AuxMetadata;
use std::sync::atomic::{AtomicBool, Ordering};

/// Count tracks accepted for playback in `guild_id`.
fn note_started(sources: impl IntoIterator<Item = Source>, guild_id: GuildId) {
    for source in sources {
        crack_metrics::track_started(source, guild_id.get());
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

/// Says once, however many tracks the node rescues, that it did: sends the
/// notice the first time a result is [`Via::Node`].
///
/// The notice goes out as the result comes back, before the track is filled
/// into its place, and a lost notice is logged and costs the user nothing.
struct Noticing<'a, S: ReplySink> {
    sink: &'a S,
    said: AtomicBool,
}

impl<'a, S: ReplySink> Noticing<'a, S> {
    fn new(sink: &'a S) -> Self {
        Self {
            sink,
            said: AtomicBool::new(false),
        }
    }

    /// Note that a track was found `via` the node or not.
    async fn saw(&self, via: Via) {
        if via == Via::Node && !self.said.swap(true, Ordering::SeqCst) {
            // A lost notice must not cost the user the track.
            let donate = std::env::var(DONATE_URL_VAR).ok();
            let notice = CrackedMessage::Other(rescue_notice(donate.as_deref()));
            if let Err(e) = courier::reply_on(self.sink, &notice, &RenderCx::now(), false).await {
                tracing::warn!("could not send the Lavalink rescue notice: {e}");
            }
        }
    }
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

/// What a lookup is asked for, for a place in the queue.
fn for_place(at: Place) -> For {
    match at {
        Place::Back => For::Back,
        Place::Next => For::Front,
    }
}

/// Who asked for a `/play`, and what for: worked out once per command.
struct Ask<'a> {
    guild: GuildId,
    user: UserId,
    /// The requester's name, for the play log and the Lavalink entry.
    username: &'a str,
}

/// Look `query_type` up through the bot-wide resolver and put the track in the
/// place `r` holds. The lookup runs with no lease held: the lease is taken again
/// only for the fill. The queue entry carries `ask`'s requester, and `log`
/// writes the play-log row (the metadata, the requester's id and name) when the
/// lookup produced metadata, before the fill and whether or not it succeeds: a
/// play that fell back, or was rescued, is still a play.
///
/// A lookup that `/stop` or `/leave` cancelled gives the place up quietly:
/// nothing is queued and no error names the track.
async fn lookup_and_settle<S: ReplySink>(
    data: &MusicData,
    sink: &S,
    actor: Actor,
    r: Reservation,
    ask: Ask<'_>,
    query_type: &QueryType,
    log: impl FnOnce(AuxMetadata, Option<UserId>, Option<String>),
) -> Result<PlayedInto, CrackedError> {
    let source = source_of(query_type);
    let at = for_place(r.at());
    let job = Job {
        guild: ask.guild,
        owner: Requester::User(ask.user),
        kind: Kind::Single,
        block: None,
        place: Some(r.id()),
        label: label_of(query_type),
    };
    let lookup = Lookup {
        query: query_type.clone(),
        at,
    };
    let notice = Noticing::new(sink);
    let queued = match data.resolver.run(job, lookup).await {
        Err(RunError::Cancelled) => {
            ops::fail(r).await;
            return Ok(PlayedInto::Removed);
        },
        Err(RunError::Lookup(e)) => Err(CrackedError::from(e)),
        Ok(found) => {
            notice.saw(found.via).await;
            if let Some(metadata) = found.metadata.clone() {
                log(metadata, Some(ask.user), Some(ask.username.to_owned()));
            }
            Ok(new_track(found.source, found.metadata, Some(ask.user)))
        },
    };
    let played = settle(data, actor, r, queued).await;
    if let Ok(PlayedInto::Queued(_)) = &played {
        note_started([source], ask.guild);
    }
    played
}

/// Resolve `query_type` and put the track in the place `r` holds.
///
/// The resolve is the slow leg (8-15s cold via `ct_client`, or the
/// fallback resolver) and runs with no lease held: the lease is taken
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
    let user = ctx.author().id;
    let username = ctx.author().name.to_string();
    lookup_and_settle(
        &ctx.data().music_data(),
        &PoiseReplies(ctx),
        Actor::from_ctx(&ctx),
        r,
        Ask {
            guild: guild_id,
            user,
            username: &username,
        },
        query_type,
        |metadata, user_id, username| ctx.queue_metadata_write(metadata, user_id, username),
    )
    .await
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

/// How often a load checks that it still has places to fill while it waits
/// for the next result.
const LIST_TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// What one list load works on: the queries and whose places they fill.
struct ListJob<'a> {
    data: &'a MusicData,
    guild: GuildId,
    actor: Actor,
    owner: Requester,
    /// Who asked, and their name, for every lookup of the load.
    user: UserId,
    username: String,
    queries: Vec<QueryType>,
    /// The mode the guild's queue plays in. 🪤 The lease below is taken on
    /// [`MusicData`], which knows no settings and so sets no mode: a list
    /// loaded into a fresh queue (after a restart or a `/leave`) played
    /// linear whatever the guild's setting, v0.55.0 to v0.56.2.
    mode: crack_music::music::play_order::PlayMode,
    /// Where the block goes: the back, or where a single play-next track goes.
    /// Placement only: every lookup of a list is asked for the back, so it
    /// keeps the node rescue a single play-next lookup does without.
    at: Place,
}

/// Put every query of `job` in the queue at once as loading places of one
/// block, say so on `reply`, then look the queries up through the bot-wide
/// resolver and settle each place as its result arrives, in whatever order.
///
/// The queue plays a block in block order whatever order its places fill in,
/// so a slow first lookup holds up nothing but its own place. The load has at
/// most as many places with the resolver as the resolver runs at once, and
/// asks for the next only as one ends: a place removed meanwhile is never
/// looked up. The load ends when none of its places is pending, or when
/// `/stop` or `/leave` cancelled it.
///
/// The lease is held for the reservation only. `log` writes the play-log line
/// of a found track, run only once its place is known to still be wanted; and
/// `redraw` repaints the queue message. Neither runs with the lease held.
///
/// However many tracks the node rescues, the user is told once, on `sink`.
///
/// Returns what was queued, and why the load stopped early if it did. An empty
/// `queued` with names in `missing` is the error "None of the tracks could be
/// found".
async fn load_list<S, L, D, DFut>(
    sink: &S,
    reply: &S::Handle,
    job: ListJob<'_>,
    log: L,
    redraw: D,
) -> (ListOutcome, Result<(), CrackedError>)
where
    S: ReplySink,
    L: Fn(AuxMetadata, Option<UserId>, Option<String>),
    D: Fn() -> DFut,
    DFut: std::future::Future<Output = ()>,
{
    let ListJob {
        data,
        guild,
        actor,
        owner,
        user,
        username,
        queries,
        mode,
        at,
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
    ops::set_mode(&guard, mode);
    // One block for the whole list; each place stops loading as it is given up
    // or filled, and the block when the last of them is.
    let reservations = ops::reserve_many(
        &guard,
        owner,
        truncate_label(&format!("{total} tracks")),
        labels.clone(),
        at,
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
    let mut last_redraw = tokio::time::Instant::now();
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
        let notice = Noticing::new(sink);
        let (live, notice) = (&live, &notice);
        // One lookup: the resolver's turn, then the notice on a rescue.
        let start = |query: QueryType, label: String, r: Reservation| async move {
            let source = source_of(&query);
            // As when a single track resolves: autoplay may have refilled its
            // buffer meanwhile.
            data.autoplay_buffer.clear(guild);
            let job = Job {
                guild,
                owner,
                kind: Kind::List,
                block: Some(r.block()),
                place: Some(r.id()),
                label: label.clone(),
            };
            // 🪤 Always `For::Back`, whatever the list's place. `For::Front` is
            // the yt-dlp path alone: it skips the client and the Lavalink
            // node, so a play-next list asked that way lost the rescue and its
            // notice. Where the list goes in the queue is `at`'s business; how
            // a track is looked up is not, so this does not follow the
            // single-track mapping in `lookup_and_settle`.
            let lookup = Lookup {
                query,
                at: For::Back,
            };
            let result = data.resolver.run(job, lookup).await;
            if let Ok(found) = &result {
                notice.saw(found.via).await;
            }
            (label, source, r, result)
        };
        let window = data.resolver.limit().max(1);
        let mut waiting = queries.into_iter().zip(labels).zip(reservations);
        let mut results = FuturesUnordered::new();
        // The redraw in flight, if any: at most one. It is polled beside the
        // lookups, never awaited on its own. 🪤 Awaiting it inline stopped
        // every lookup in flight for as long as Discord took over the edit
        // (seconds, once its per-channel edit limit bit): a 166-track list
        // spent 176 of its 250 seconds that way (v0.56.0).
        let mut drawing = FuturesUnordered::new();
        loop {
            // Keep the resolver's worth of places asked for; one gone while it
            // waited its turn gets no lookup.
            while results.len() < window {
                let Some(((query, label), r)) = waiting.next() else {
                    break;
                };
                if live(r.id()) {
                    results.push(start(query, label, r));
                }
            }
            // A tick, so a lookup that never returns cannot keep a load alive
            // whose places are all gone.
            let waited = loop {
                tokio::select! {
                    biased;
                    Some(took) = drawing.next(), if !drawing.is_empty() => {
                        note_redraw(took);
                    },
                    next = tokio::time::timeout(LIST_TICK, results.next()) => break next,
                }
            };
            let next = match waited {
                Ok(next) => next,
                Err(_) => {
                    if ids.iter().any(|id| live(*id)) {
                        continue;
                    }
                    break;
                },
            };
            let Some((label, source, r, result)) = next else {
                break;
            };
            let result = match result {
                // Stopped: give this place and every other up, quietly.
                Err(RunError::Cancelled) => break,
                Ok(found) => Ok(found),
                Err(RunError::Lookup(e)) => Err(CrackedError::from(e)),
            };
            // A place removed while its lookup ran is neither queued nor
            // missing, and its play is not logged.
            if live(r.id()) {
                match result {
                    Ok(found) => {
                        if let Some(metadata) = found.metadata.clone() {
                            log(metadata, Some(user), Some(username.clone()));
                        }
                        let track = new_track(found.source, found.metadata, Some(user));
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
                if last_redraw.elapsed() >= REDRAW_INTERVAL && drawing.is_empty() {
                    let began = tokio::time::Instant::now();
                    last_redraw = began;
                    let draw = redraw();
                    drawing.push(async move {
                        draw.await;
                        began.elapsed()
                    });
                }
            }
            // Dropping `results` gives up every place still held and cancels
            // the lookups in flight.
            if !ids.iter().any(|id| live(*id)) {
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

/// A redraw slow enough to have held lookups up, had it been awaited inline,
/// is worth a log line: it is how the next slow list load gets explained.
fn note_redraw(took: std::time::Duration) {
    if took >= std::time::Duration::from_secs(1) {
        tracing::info!("list load: a queue redraw took {took:?}");
    }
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
    crate::messaging::queue_panel::redraw(
        &ctx.data(),
        std::sync::Arc::new(crate::messaging::transport::DiscordTransport::of(
            ctx.serenity_context(),
        )),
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
    keyword_list(
        ctx,
        guild_id,
        queries,
        Place::Back,
        reply,
        trace,
        |metadata, user_id, username| ctx.queue_metadata_write(metadata, user_id, username),
    )
    .await
}

/// Queue a list of keywords to be played next: the whole list goes in right
/// after the current track, in its own order, owned by whoever asked. Loaded
/// as [`queue_keyword_list_back`] loads: the places at once, the lookups a few
/// at a time. What happened is left in `trace`.
pub async fn queue_keyword_list_next(
    ctx: CrackContext<'_>,
    queries: Vec<QueryType>,
    reply: &poise::ReplyHandle<'_>,
    trace: &mut PlayTrace,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // A user queued something, so autoplay's buffered picks -- chosen from
    // what played before -- no longer apply (Ruling 49).
    ctx.data().autoplay_buffer.clear(guild_id);
    keyword_list(
        ctx,
        guild_id,
        queries,
        Place::Next,
        reply,
        trace,
        |metadata, user_id, username| ctx.queue_metadata_write(metadata, user_id, username),
    )
    .await
}

/// The body of [`queue_keyword_list_back`] and [`queue_keyword_list_next`];
/// `log` writes a found track's play-log line.
async fn keyword_list(
    ctx: CrackContext<'_>,
    guild_id: GuildId,
    queries: Vec<QueryType>,
    at: Place,
    reply: &poise::ReplyHandle<'_>,
    trace: &mut PlayTrace,
    log: impl Fn(AuxMetadata, Option<UserId>, Option<String>),
) -> Result<(), Error> {
    let user = ctx.author().id;
    // Once per command, not per track.
    let username = ctx.author().name.to_string();
    let data = ctx.data().music_data();
    let job = ListJob {
        data: &data,
        guild: guild_id,
        actor: Actor::from_ctx(&ctx),
        owner: Requester::User(user),
        user,
        username,
        queries,
        mode: crate::music::effective_play_mode(&ctx.data(), guild_id).await,
        at,
    };
    let (outcome, result) = load_list(&PoiseReplies(ctx), reply, job, log, || {
        redraw_queue(ctx, guild_id)
    })
    .await;
    end_list(trace, outcome, result)
}

/// Queue an already-resolved list of tracks to play next: one block right after
/// the current track, in list order, owned by whoever asked.
///
/// For `/playnext` with a YouTube playlist. The playlist page already gave
/// every entry's link, title, length and thumbnail, so no entry is looked up:
/// the places are reserved as a list's places are, then filled at once. 🪤
/// `/playnext` used to read the playlist with `rusty_ytdl::Playlist::get`,
/// which fails on the pages YouTube serves today (see `crack_testing::
/// yt_playlist`), and then sent every entry through the resolver again for a
/// `get_info` it did not need. What happened is left in `trace`.
pub async fn queue_resolved_list_next(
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
    if tracks.is_empty() {
        return Err(CrackedError::Other("Playlist resolved to no playable tracks").into());
    }
    let user = ctx.author().id;
    let tracks = tracks
        .into_iter()
        .map(|t| t.with_user_id(user))
        .collect::<Vec<_>>();
    ctx.send_resolved_metadata_write_msgs(&tracks);
    let data = ctx.data().music_data();
    // 🪤 As in `load_list`: the lease is taken on `MusicData`, which sets no
    // mode, so a fresh queue would otherwise play this list linear.
    let mode = crate::music::effective_play_mode(&ctx.data(), guild_id).await;
    let (outcome, mut result) = fill_resolved_next(
        &data,
        guild_id,
        Actor::from_ctx(&ctx),
        user,
        mode,
        label,
        &tracks,
    )
    .await;
    note_started(
        std::iter::repeat_n(Source::Youtube, outcome.queued),
        guild_id,
    );
    redraw_queue(ctx, guild_id).await;
    let line = CrackedMessage::Other(list_reply_line(&outcome));
    if let Err(e) = courier::edit_reply_on(&PoiseReplies(ctx), reply, &line, &RenderCx::now()).await
    {
        tracing::warn!("Failed to say the list is queued: {e:?}");
    }
    if result.is_ok() && outcome.queued == 0 && !outcome.missing.is_empty() {
        result = Err(CrackedError::Other("None of the tracks could be found"));
    }
    end_list(trace, outcome, result)
}

/// The body of [`queue_resolved_list_next`] that needs no command context:
/// reserve one place per track right after the current one, as one block owned
/// by `user`, and fill each with its track. Nothing is looked up.
///
/// Returns what was queued, and why it stopped early if it did.
async fn fill_resolved_next(
    data: &MusicData,
    guild: GuildId,
    actor: Actor,
    user: UserId,
    mode: crack_music::music::play_order::PlayMode,
    label: &str,
    tracks: &[ResolvedTrack<'static>],
) -> (ListOutcome, Result<(), CrackedError>) {
    let mut outcome = ListOutcome {
        queued: 0,
        total: tracks.len(),
        missing: Vec::new(),
    };
    let labels: Vec<String> = tracks
        .iter()
        .map(|t| truncate_label(&t.get_title()))
        .collect();
    let guard = match data
        .lock_queue(guild, PlaybackOwner::Free, actor.clone())
        .await
    {
        Ok(guard) => guard,
        Err(e) => return (outcome, Err(e)),
    };
    ops::set_mode(&guard, mode);
    let reservations = ops::reserve_many(
        &guard,
        Requester::User(user),
        truncate_label(label),
        labels.clone(),
        Place::Next,
    )
    .await;
    drop(guard);
    let client = http_utils::get_client_old().clone();
    for ((track, label), r) in tracks.iter().zip(labels).zip(reservations) {
        match settle(data, actor.clone(), r, build_track(track, &client)).await {
            Ok(PlayedInto::Queued(_)) => outcome.queued += 1,
            Ok(PlayedInto::Removed) => {},
            Ok(PlayedInto::GameInProgress) => {
                return (outcome, Err(CrackedError::GameInProgress));
            },
            // The link could not be built into a track: its place is given up.
            Err(_) => outcome.missing.push(label),
        }
    }
    (outcome, Ok(()))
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
    drop(guard);
    crate::messaging::queue_panel::redraw(
        &ctx.data(),
        std::sync::Arc::new(crate::messaging::transport::DiscordTransport::of(
            ctx.serenity_context(),
        )),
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

#[cfg(test)]
mod play_history_wiring_tests {
    //! Regression guard for #486, REWRITTEN after the first version of it
    //! passed while the bug was still live.
    //!
    //! v0.9.3 wired the three single-track call sites and this test asserted
    //! exactly those three. It was green, and a Spotify playlist still wrote
    //! nothing -- because the LIST paths (`queue_keyword_list_back`,
    //! `queue_keyword_list_next`, `queue_resolved_list_back`) had no metadata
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
        ("queue_resolved_list_next", Logs),
        ("queue_keyword_list_back", Logs),
        ("queue_keyword_list_next", Logs),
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
            Primitive("no production caller: play-next lists go through the list loader"),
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
        "send_resolved_metadata_write_msgs(",
        "queue_metadata_write(",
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
    use crack_music::music::lookup::{note_resolve, note_resolve_attempts, source_of_url};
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
    use crack_music::music::lookup::lavalink_link;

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
    use crack_music::music::player::PlaySource;
    use crack_music::music::queue::new_track;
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
mod backend_tests {
    //! `/play` over the backend: what a single track asks, tells and logs.
    use super::*;
    use crate::messaging::test_support::{FakeReplies, ReplyOp};
    use crack_music::music::lookup::ScriptedBackend;
    use crack_music::music::ops::test_support::{test_music_data, GUILD};
    use crack_music::music::resolver::{Outcome, Resolver};
    use std::sync::{Arc, Mutex};

    const USER: UserId = UserId::new(9);

    fn actor() -> Actor {
        Actor::web(USER, "test")
    }

    /// One play-log write, as the command is asked to make it.
    struct Row {
        metadata: AuxMetadata,
        user_id: Option<UserId>,
        username: Option<String>,
    }

    /// The test data whose resolver asks `scripted`.
    fn data_over(scripted: &Arc<ScriptedBackend>) -> MusicData {
        MusicData {
            resolver: Resolver::new(4, scripted.clone()),
            ..test_music_data()
        }
    }

    /// One single-track `/play` of `query` at the back, over `scripted`:
    /// the play-log lines, the replies and what the play came to.
    async fn play(
        scripted: &Arc<ScriptedBackend>,
        query: &QueryType,
    ) -> (Vec<Row>, FakeReplies, Result<PlayedInto, CrackedError>) {
        let data = data_over(scripted);
        let replies = FakeReplies::default();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let r = hold(&guard, USER, query, Place::Back).await;
        drop(guard);
        let logs = Mutex::new(Vec::new());
        let played = lookup_and_settle(
            &data,
            &replies,
            actor(),
            r,
            Ask {
                guild: GUILD,
                user: USER,
                username: "Ada",
            },
            query,
            |metadata, user_id, username| {
                logs.lock().unwrap().push(Row {
                    metadata,
                    user_id,
                    username,
                });
            },
        )
        .await;
        (logs.into_inner().unwrap(), replies, played)
    }

    fn notices(replies: &FakeReplies) -> Vec<ReplyOp> {
        replies
            .ops()
            .into_iter()
            .filter(|op| matches!(op, ReplyOp::Send { text, .. } if text.contains("YouTube blocked your link")))
            .collect()
    }

    #[tokio::test]
    async fn a_single_play_queues_the_author_as_requester_and_logs_their_id_and_name() {
        let scripted = Arc::new(ScriptedBackend::new());
        let query = QueryType::Keywords("song".into());
        let (logs, replies, played) = play(&scripted, &query).await;
        let Ok(PlayedInto::Queued(entry)) = played else {
            panic!("expected a fill: {played:?}");
        };
        assert_eq!(entry.requester, Some(Requester::from_stored(USER)));
        assert_eq!(entry.meta.and_then(|m| m.title).as_deref(), Some("song"));
        let asked = scripted.lookups();
        assert_eq!(asked.len(), 1, "asked once");
        assert_eq!(asked[0].at, For::Back);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].metadata.title.as_deref(), Some("song"));
        assert_eq!(logs[0].user_id, Some(USER));
        assert_eq!(logs[0].username.as_deref(), Some("Ada"));
        assert!(replies.ops().is_empty(), "no notice for an ordinary play");
    }

    #[tokio::test]
    async fn a_place_for_the_next_track_asks_for_the_front_chain() {
        let scripted = Arc::new(ScriptedBackend::new());
        let data = data_over(&scripted);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let query = QueryType::Keywords("song".into());
        let r = hold(&guard, USER, &query, Place::Next).await;
        drop(guard);
        let played = lookup_and_settle(
            &data,
            &FakeReplies::default(),
            actor(),
            r,
            Ask {
                guild: GUILD,
                user: USER,
                username: "Ada",
            },
            &query,
            |_, _, _| {},
        )
        .await;
        assert!(matches!(played, Ok(PlayedInto::Queued(_))), "{played:?}");
        assert_eq!(scripted.lookups()[0].at, For::Front);
    }

    #[tokio::test]
    async fn a_node_rescue_sends_the_notice_once() {
        let scripted = Arc::new(ScriptedBackend::new().rescued("song"));
        let (logs, replies, played) = play(&scripted, &QueryType::Keywords("song".into())).await;
        assert!(matches!(played, Ok(PlayedInto::Queued(_))), "{played:?}");
        assert_eq!(notices(&replies).len(), 1, "{:?}", replies.ops());
        assert_eq!(logs.len(), 1, "the rescued track is still a play");
    }

    /// One play of `query` over `scripted`, left on a data whose resolver
    /// the test can ask what it recorded.
    async fn play_recorded(
        scripted: &Arc<ScriptedBackend>,
        query: &QueryType,
    ) -> (MusicData, uuid::Uuid, Result<PlayedInto, CrackedError>) {
        let data = data_over(scripted);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let r = hold(&guard, USER, query, Place::Back).await;
        drop(guard);
        let id = r.id();
        let played = lookup_and_settle(
            &data,
            &FakeReplies::default(),
            actor(),
            r,
            Ask {
                guild: GUILD,
                user: USER,
                username: "Ada",
            },
            query,
            |_, _, _| {},
        )
        .await;
        (data, id, played)
    }

    #[tokio::test]
    async fn a_single_play_runs_as_a_resolver_job() {
        let scripted = Arc::new(ScriptedBackend::new());
        let query = QueryType::Keywords("song".into());
        let (data, id, played) = play_recorded(&scripted, &query).await;
        assert!(matches!(played, Ok(PlayedInto::Queued(_))), "{played:?}");
        let view = data.resolver.snapshot();
        assert_eq!(view.recent.len(), 1);
        let record = &view.recent[0];
        assert_eq!(record.job.kind, Kind::Single);
        assert_eq!(record.job.guild, GUILD);
        assert_eq!(record.job.owner, Requester::User(USER));
        assert_eq!(record.job.place, Some(id));
        assert_eq!(record.job.label, "song");
        assert_eq!(record.outcome, Outcome::Found);
    }

    #[tokio::test]
    async fn a_failed_single_lookup_is_recorded_not_found_and_gives_its_place_up() {
        let scripted = Arc::new(ScriptedBackend::new().failing("song"));
        let query = QueryType::Keywords("song".into());
        let (data, id, played) = play_recorded(&scripted, &query).await;
        assert!(played.is_err());
        let view = data.resolver.snapshot();
        assert_eq!(view.recent.len(), 1);
        assert_eq!(view.recent[0].job.place, Some(id));
        assert_eq!(view.recent[0].outcome, Outcome::NotFound);
        assert!(data.queues.get(GUILD).entries().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_single_lookup_gives_its_place_up_without_an_error() {
        let scripted = Arc::new(ScriptedBackend::new().hanging("song"));
        let query = QueryType::Keywords("song".into());
        let data = data_over(&scripted);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let r = hold(&guard, USER, &query, Place::Back).await;
        drop(guard);
        let replies = FakeReplies::default();
        let play = lookup_and_settle(
            &data,
            &replies,
            actor(),
            r,
            Ask {
                guild: GUILD,
                user: USER,
                username: "Ada",
            },
            &query,
            |_, _, _| {},
        );
        let stop = async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            data.resolver.cancel_guild(GUILD)
        };
        let (played, told) = tokio::join!(play, stop);
        assert_eq!(told, 1);
        assert!(matches!(played, Ok(PlayedInto::Removed)), "{played:?}");
        assert!(data.queues.get(GUILD).entries().is_empty());
    }

    #[tokio::test]
    async fn a_failed_lookup_says_nothing_and_logs_nothing() {
        let scripted = Arc::new(ScriptedBackend::new().failing("song"));
        let (logs, replies, played) = play(&scripted, &QueryType::Keywords("song".into())).await;
        assert!(played.is_err());
        assert!(logs.is_empty());
        assert!(replies.ops().is_empty());
    }
}

#[cfg(test)]
mod list_tests {
    //! The list loader over a queue with no Discord and a scripted resolver:
    //! what the queue and the reply show while lookups are out, and what is
    //! left when they land in the wrong order, fail, or are cut off.
    use super::*;
    use crate::messaging::test_support::{FakeReplies, ReplyOp};
    use crack_music::music::lookup::{Found, LookupError, ScriptedBackend};
    use crack_music::music::ops::test_support::{fake_player, test_music_data, GUILD};
    use crack_music::music::play_order::PlayMode;
    use crack_music::music::player::FakeCall;
    use crack_music::music::resolver::Resolver;
    use serenity::async_trait;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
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

    type Hook = Box<dyn Fn(&Lookup) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

    /// A [`ScriptedBackend`] that also counts lookups in flight and can run
    /// something (a removal, a stop) as each lookup starts.
    struct Probe {
        inner: Arc<ScriptedBackend>,
        hook: Option<Hook>,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    impl Probe {
        fn new(inner: ScriptedBackend) -> Self {
            Self {
                inner: Arc::new(inner),
                hook: None,
                in_flight: AtomicUsize::new(0),
                max_in_flight: AtomicUsize::new(0),
            }
        }

        fn on_lookup(mut self, hook: Hook) -> Self {
            self.hook = Some(hook);
            self
        }

        /// The scripted backend underneath, for a hook that asks what it was asked.
        fn scripted(&self) -> Arc<ScriptedBackend> {
            self.inner.clone()
        }

        fn asked(&self) -> Vec<String> {
            self.inner.asked()
        }
    }

    #[async_trait]
    impl crack_music::music::lookup::Backend for Probe {
        async fn resolve(&self, lookup: Lookup) -> Result<Found, LookupError> {
            if let Some(hook) = &self.hook {
                hook(&lookup).await;
            }
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            let found = self.inner.resolve(lookup).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            found
        }
    }

    /// `data` with a resolver of `limit` over `script`. Clones of `data` made
    /// before share its queues, so a hook can hold one.
    fn over(data: MusicData, script: &Arc<Probe>, limit: usize) -> MusicData {
        MusicData {
            resolver: Resolver::new(limit, script.clone()),
            ..data
        }
    }

    /// One play-log write, as the load is asked to make it.
    struct Row {
        metadata: AuxMetadata,
        user_id: Option<UserId>,
        username: Option<String>,
    }

    /// The play-log lines a load wrote.
    #[derive(Default)]
    struct Logs(Mutex<Vec<Row>>);

    impl Logs {
        fn put(&self, line: Row) {
            self.0.lock().unwrap().push(line);
        }

        fn titles(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|l| l.metadata.title.clone().unwrap_or_default())
                .collect()
        }
    }

    fn job(data: &MusicData, queries: Vec<QueryType>) -> ListJob<'_> {
        ListJob {
            data,
            guild: GUILD,
            actor: actor(),
            owner: Requester::User(USER),
            user: USER,
            username: "tester".to_owned(),
            queries,
            mode: PlayMode::Linear,
            at: Place::Back,
        }
    }

    fn named(prefix: &str, n: usize) -> Vec<QueryType> {
        (0..n)
            .map(|i| QueryType::Keywords(format!("{prefix}{i}")))
            .collect()
    }

    /// A load of `queries` into the place `at`.
    async fn load_at(
        data: &MusicData,
        replies: &FakeReplies,
        queries: Vec<QueryType>,
        at: Place,
    ) -> (ListOutcome, Result<(), CrackedError>) {
        let job = ListJob {
            at,
            ..job(data, queries)
        };
        load_list(replies, &7, job, |_, _, _| {}, || async {}).await
    }

    fn titles(data: &MusicData) -> Vec<String> {
        data.queues
            .get(GUILD)
            .entries()
            .iter()
            .map(|e| {
                e.meta
                    .as_ref()
                    .and_then(|m| m.title.clone())
                    .unwrap_or_default()
            })
            .collect()
    }

    async fn load(
        data: &MusicData,
        replies: &FakeReplies,
        n: usize,
    ) -> (ListOutcome, Result<(), CrackedError>) {
        load_list(
            replies,
            &7,
            job(data, queries(n)),
            |_, _, _| {},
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

    /// Remove the place titled `title` from the queue, as a user would.
    async fn remove_place(data: &MusicData, title: &str) {
        let id = data
            .queues
            .get(GUILD)
            .entries()
            .iter()
            .find(|e| e.meta.as_ref().and_then(|m| m.title.as_deref()) == Some(title))
            .expect("the place is in the queue")
            .id;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        assert!(crack_music::music::queue::remove_by_id(&guard, id).await);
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
        let base = test_music_data();
        let replies = Arc::new(FakeReplies::default());
        let seen = Arc::new(Mutex::new(None));
        let queue = base.queues.get(GUILD);
        let script = Arc::new(Probe::new(ScriptedBackend::new()).on_lookup(Box::new({
            let (seen, replies) = (seen.clone(), replies.clone());
            move |_| {
                seen.lock()
                    .unwrap()
                    .get_or_insert_with(|| (queue.entries(), replies.ops()));
                Box::pin(async {})
            }
        })));
        let data = over(base, &script, 4);
        let (outcome, result) = load(&data, &replies, 3).await;
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 3);
        let (during, ops) = seen.lock().unwrap().take().expect("the resolver ran");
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

    #[tokio::test(start_paused = true)]
    async fn places_fill_as_lookups_land_and_the_list_still_plays_in_order() {
        let script = Arc::new(Probe::new(
            ScriptedBackend::new().delay("q0", Duration::from_secs(5)),
        ));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let logs = Logs::default();
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(3)),
            |metadata, user_id, username| {
                logs.put(Row {
                    metadata,
                    user_id,
                    username,
                });
            },
            || async {},
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 3);
        assert_eq!(
            logs.titles(),
            ["q1", "q2", "q0"],
            "place 2 was filled before place 1"
        );
        data.queues.get(GUILD).settled().await;
        let ids: Vec<_> = entries(&data).into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            plays(&data),
            vec![ids[0]],
            "the only play request is place 1's, once it filled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_first_lookup_does_not_hold_the_rest() {
        let script = Arc::new(Probe::new(ScriptedBackend::new().hanging("q0")));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let look = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            entries(&data)
        };
        let ((outcome, result), during) = tokio::join!(load(&data, &replies, 4), look);
        let pending: Vec<bool> = during.iter().map(|(_, p)| *p).collect();
        assert_eq!(
            pending,
            [true, false, false, false],
            "only the slow place is still loading"
        );
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 3);
        assert_eq!(outcome.missing, ["q0"]);
    }

    /// v0.55.0 to v0.56.2 left a fresh queue linear: only a lease taken
    /// through `Data` set the mode, and the list load takes its own.
    #[tokio::test(start_paused = true)]
    async fn a_list_sets_the_queue_to_the_guilds_play_mode() {
        let script = Arc::new(Probe::new(ScriptedBackend::new()));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        assert_eq!(
            data.queues.get(GUILD).mode(),
            PlayMode::Linear,
            "a fresh queue"
        );
        let round_robin = ListJob {
            mode: PlayMode::RoundRobin,
            ..job(&data, queries(2))
        };
        let (outcome, _) = load_list(&replies, &7, round_robin, |_, _, _| {}, || async {}).await;
        assert_eq!(outcome.queued, 2);
        assert_eq!(data.queues.get(GUILD).mode(), PlayMode::RoundRobin);
    }

    /// v0.56.0 awaited the redraw inline: with a redraw of 30 s begun at 4 s,
    /// the last four places stayed loading until 34 s.
    #[tokio::test(start_paused = true)]
    async fn a_slow_redraw_does_not_hold_the_lookups() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..12 {
            scripted = scripted.delay(&format!("q{i}"), Duration::from_secs(2));
        }
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let draws = std::sync::atomic::AtomicUsize::new(0);
        // The first redraw (before any lookup) is instant; each later one
        // takes half a minute, as a rate-limited Discord edit can.
        let redraw = || {
            let nth = draws.fetch_add(1, Ordering::SeqCst);
            async move {
                if nth > 0 {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            }
        };
        let loading = load_list(&replies, &7, job(&data, queries(12)), |_, _, _| {}, redraw);
        let look = async {
            tokio::time::sleep(Duration::from_secs(7)).await;
            entries(&data)
        };
        let ((outcome, result), during) = tokio::join!(loading, look);
        assert!(
            draws.load(Ordering::SeqCst) >= 2,
            "a redraw ran during the load"
        );
        assert!(
            during.iter().all(|(_, pending)| !pending),
            "every place is filled at 7 s, redraw or no redraw: {during:?}"
        );
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 12);
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_uses_the_bot_wide_limit() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..6 {
            scripted = scripted.delay(&format!("q{i}"), Duration::from_millis(15));
        }
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 2);
        let (a, b) = (FakeReplies::default(), FakeReplies::default());
        let ((one, _), (two, _)) = tokio::join!(load(&data, &a, 6), load(&data, &b, 6));
        assert_eq!((one.queued, two.queued), (6, 6));
        assert_eq!(
            script.max_in_flight.load(Ordering::SeqCst),
            2,
            "two lists at once share the limit"
        );
    }

    #[tokio::test]
    async fn a_next_list_belongs_to_the_requester_not_to_autoplay() {
        let script = Arc::new(Probe::new(ScriptedBackend::new()));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        // The queue already has more than one entry, as when the bug showed.
        let (_, first) = load_at(&data, &replies, named("b", 3), Place::Back).await;
        assert!(first.is_ok());
        let (outcome, result) = load_at(&data, &replies, named("n", 2), Place::Next).await;
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 2);
        let queue = data.queues.get(GUILD);
        let blocks = queue.blocks();
        assert!(!blocks.is_empty());
        assert!(
            blocks.iter().all(|b| b.owner == Requester::User(USER)),
            "{blocks:?}"
        );
        assert!(queue
            .entries()
            .iter()
            .all(|e| e.requester == Some(Requester::User(USER))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_next_list_never_has_more_than_the_limit_in_flight() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..8 {
            scripted = scripted.delay(&format!("n{i}"), Duration::from_millis(15));
        }
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 2);
        let replies = FakeReplies::default();
        let (outcome, result) = load_at(&data, &replies, named("n", 8), Place::Next).await;
        assert!(result.is_ok());
        assert_eq!(outcome.queued, 8);
        assert_eq!(script.max_in_flight.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_next_list_plays_in_list_order_ahead_of_a_back_list() {
        let script = Arc::new(Probe::new(ScriptedBackend::new()));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        load_at(&data, &replies, named("b", 3), Place::Back)
            .await
            .1
            .unwrap();
        load_at(&data, &replies, named("n", 3), Place::Next)
            .await
            .1
            .unwrap();
        assert_eq!(titles(&data), ["b0", "n0", "n1", "n2", "b1", "b2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_ends_a_next_load_at_once() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..6 {
            scripted = scripted.hanging(&format!("n{i}"));
        }
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 2);
        let replies = FakeReplies::default();
        let started = tokio::time::Instant::now();
        let stop = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            data.resolver.cancel_guild(GUILD)
        };
        let ((outcome, result), told) =
            tokio::join!(load_at(&data, &replies, named("n", 6), Place::Next), stop);
        assert!(told >= 1);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 0);
        assert!(entries(&data).iter().all(|(_, pending)| !pending));
        assert_eq!(script.asked().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_ends_a_load_at_once() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..6 {
            scripted = scripted.hanging(&format!("q{i}"));
        }
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 2);
        let replies = FakeReplies::default();
        let started = tokio::time::Instant::now();
        let stop = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            data.resolver.cancel_guild(GUILD)
        };
        let ((outcome, result), told) = tokio::join!(load(&data, &replies, 6), stop);
        assert!(told >= 1, "something was in flight");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no waiting out the lookups"
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 0);
        assert!(outcome.missing.is_empty(), "a stopped place is not missing");
        assert!(
            entries(&data).iter().all(|(_, pending)| !pending),
            "nothing pending remains"
        );
        assert_eq!(script.asked().len(), 2, "no more lookups were started");
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_list_load_gives_up_its_places_and_frees_its_slots() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..6 {
            scripted = scripted.hanging(&format!("q{i}"));
        }
        scripted = scripted
            .delay("z0", Duration::from_secs(1))
            .delay("z1", Duration::from_secs(1));
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 2);
        let replies = FakeReplies::default();
        // The command goes away mid-load.
        let cut = tokio::time::timeout(Duration::from_secs(5), load(&data, &replies, 6)).await;
        assert!(cut.is_err(), "the load was still running");
        assert!(
            entries(&data).iter().all(|(_, pending)| !pending),
            "no place of the list is left pending"
        );
        let view = data.resolver.snapshot();
        assert_eq!((view.running.len(), view.waiting.len()), (0, 0));
        // `limit` further jobs all start at once.
        let job = |label: &str| Job {
            guild: GUILD,
            owner: Requester::User(USER),
            kind: Kind::Single,
            block: None,
            place: None,
            label: label.to_owned(),
        };
        let lookup = |label: &str| Lookup {
            query: QueryType::Keywords(label.to_owned()),
            at: For::Back,
        };
        let before = tokio::time::Instant::now();
        let (a, b) = tokio::join!(
            data.resolver.run(job("z0"), lookup("z0")),
            data.resolver.run(job("z1"), lookup("z1")),
        );
        assert!(a.is_ok() && b.is_ok());
        assert!(
            before.elapsed() < Duration::from_millis(1500),
            "both started at once, so no slot was still held"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_play_gets_a_turn_while_two_lists_are_loading() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..6 {
            scripted = scripted.delay(&format!("q{i}"), Duration::from_secs(1));
        }
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 2);
        let (a, b) = (FakeReplies::default(), FakeReplies::default());
        let started = tokio::time::Instant::now();
        let single = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let query = QueryType::Keywords("song".into());
            let guard = data
                .lock_queue(GUILD, PlaybackOwner::Free, actor())
                .await
                .unwrap();
            let r = hold(&guard, USER, &query, Place::Back).await;
            drop(guard);
            let replies = FakeReplies::default();
            let played = lookup_and_settle(
                &data,
                &replies,
                actor(),
                r,
                Ask {
                    guild: GUILD,
                    user: USER,
                    username: "tester",
                },
                &query,
                |_, _, _| {},
            )
            .await;
            (played, started.elapsed())
        };
        let (_, _, (played, took)) = tokio::join!(load(&data, &a, 6), load(&data, &b, 6), single);
        assert!(matches!(played, Ok(PlayedInto::Queued(_))), "{played:?}");
        // The two lists need 12 lookups at 2 a second: 6 s. The single did not
        // wait for them.
        assert!(took <= Duration::from_secs(2), "took {took:?}");
    }

    #[tokio::test]
    async fn a_missing_track_gives_up_its_place_and_is_named() {
        let script = Arc::new(Probe::new(ScriptedBackend::new().failing("q0")));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let (outcome, result) = load(&data, &replies, 3).await;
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

    #[tokio::test(start_paused = true)]
    #[expect(
        clippy::disallowed_methods,
        reason = "the queue's own stop, without the ops' Discord surface"
    )]
    async fn no_more_lookups_start_after_stop() {
        let base = test_music_data();
        let stopped_at = Arc::new(AtomicUsize::new(usize::MAX));
        let probe = Probe::new(
            ScriptedBackend::new()
                .delay("q1", Duration::from_millis(40))
                .delay("q3", Duration::from_millis(40)),
        );
        let asked = probe.scripted();
        let script = Arc::new(probe.on_lookup(Box::new({
            let (asked, data, stopped_at) = (asked.clone(), base.clone(), stopped_at.clone());
            move |_| {
                let (asked, data, stopped_at) = (asked.clone(), data.clone(), stopped_at.clone());
                Box::pin(async move {
                    // The third lookup starts once the first place is filled.
                    if asked.asked().len() == 2 {
                        let guard = data
                            .lock_queue(GUILD, PlaybackOwner::Free, actor())
                            .await
                            .unwrap();
                        crack_music::music::queue::stop_queue(&guard).await;
                        stopped_at.store(asked.asked().len(), Ordering::SeqCst);
                    }
                })
            }
        })));
        let data = over(base, &script, 2);
        let replies = FakeReplies::default();
        let (outcome, result) = load(&data, &replies, 12).await;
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
        let script = Arc::new(Probe::new(ScriptedBackend::new().hanging("q1")));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let (outcome, result) = load(&data, &replies, 3).await;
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
        let base = test_music_data();
        let script = Arc::new(
            Probe::new(
                ScriptedBackend::new()
                    .delay("q0", Duration::from_millis(10))
                    .delay("q1", Duration::from_millis(10)),
            )
            .on_lookup(Box::new({
                let data = base.clone();
                move |_| {
                    // `/leave`: the queue leaves the map; the loader still holds it.
                    data.queues.discard(GUILD);
                    Box::pin(async {})
                }
            })),
        );
        let data = over(base, &script, 2);
        let replies = FakeReplies::default();
        let (outcome, result) = load(&data, &replies, 12).await;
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
        let base = test_music_data();
        let script = Arc::new(Probe::new(ScriptedBackend::new().hanging("q0")).on_lookup(
            Box::new({
                let data = base.clone();
                move |l| {
                    let data = data.clone();
                    let stop = matches!(&l.query, QueryType::Keywords(t) if t == "q1");
                    Box::pin(async move {
                        if stop {
                            let guard = data
                                .lock_queue(GUILD, PlaybackOwner::Free, actor())
                                .await
                                .unwrap();
                            crack_music::music::queue::stop_queue(&guard).await;
                        }
                    })
                }
            }),
        ));
        let data = over(base, &script, 4);
        let replies = FakeReplies::default();
        let (_, result) = tokio::time::timeout(Duration::from_secs(30), load(&data, &replies, 4))
            .await
            .expect("the load ends once nothing is pending");
        assert!(result.is_ok(), "{result:?}");
        assert!(entries(&data).is_empty());
    }

    #[tokio::test]
    async fn a_place_removed_while_its_lookup_ran_is_not_missing_and_not_logged() {
        let base = test_music_data();
        let logs = Logs::default();
        let script = Arc::new(Probe::new(ScriptedBackend::new().failing("q2")).on_lookup(
            Box::new({
                let data = base.clone();
                move |l| {
                    let data = data.clone();
                    // q1 and q2 are removed by hand while they are looked up.
                    let gone = match &l.query {
                        QueryType::Keywords(t) if t == "q1" || t == "q2" => Some(t.clone()),
                        _ => None,
                    };
                    Box::pin(async move {
                        if let Some(title) = gone {
                            remove_place(&data, &title).await;
                        }
                    })
                }
            }),
        ));
        let data = over(base, &script, 4);
        let replies = FakeReplies::default();
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(3)),
            |metadata, user_id, username| {
                logs.put(Row {
                    metadata,
                    user_id,
                    username,
                });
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
        assert_eq!(logs.titles(), ["q0"], "only q0 was logged");
    }

    #[tokio::test]
    async fn a_list_with_several_rescued_tracks_sends_the_notice_once() {
        let script = Arc::new(Probe::new(
            ScriptedBackend::new()
                .rescued("q0")
                .rescued("q2")
                .rescued("q3"),
        ));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let (outcome, result) = load(&data, &replies, 4).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 4);
        let notices = replies
            .ops()
            .into_iter()
            .filter(|op| matches!(op, ReplyOp::Send { text, .. } if text.contains("YouTube blocked your link")))
            .count();
        assert_eq!(notices, 1, "{:?}", replies.ops());
    }

    #[tokio::test]
    async fn a_next_lists_lookups_are_asked_for_back() {
        let script = Arc::new(Probe::new(ScriptedBackend::new()));
        let data = over(test_music_data(), &script, 2);
        let replies = FakeReplies::default();
        let (outcome, result) = load_at(&data, &replies, named("n", 3), Place::Next).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 3);
        let asked = script.inner.lookups();
        assert_eq!(asked.len(), 3);
        assert!(asked.iter().all(|l| l.at == For::Back), "{asked:?}");
    }

    #[tokio::test]
    async fn a_rescued_track_on_a_next_list_sends_the_notice_once() {
        let script = Arc::new(Probe::new(
            ScriptedBackend::new().rescued("n0").rescued("n2"),
        ));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let (outcome, result) = load_at(&data, &replies, named("n", 3), Place::Next).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 3);
        let notices = replies
            .ops()
            .into_iter()
            .filter(|op| matches!(op, ReplyOp::Send { text, .. } if text.contains("YouTube blocked your link")))
            .count();
        assert_eq!(notices, 1, "{:?}", replies.ops());
    }

    #[tokio::test]
    async fn a_list_track_is_queued_for_the_requester_and_logged_under_their_name() {
        let script = Arc::new(Probe::new(ScriptedBackend::new()));
        let data = over(test_music_data(), &script, 2);
        let scripted = script.scripted();
        let replies = FakeReplies::default();
        let logs = Logs::default();
        let (outcome, _) = load_list(
            &replies,
            &7,
            job(&data, queries(3)),
            |metadata, user_id, username| {
                logs.put(Row {
                    metadata,
                    user_id,
                    username,
                });
            },
            || async {},
        )
        .await;
        assert_eq!(outcome.queued, 3);
        let lookups = scripted.lookups();
        assert_eq!(lookups.len(), 3);
        assert!(lookups.iter().all(|l| l.at == For::Back));
        for entry in data.queues.get(GUILD).entries() {
            assert_eq!(entry.requester, Some(Requester::from_stored(USER)));
        }
        let rows = logs.0.lock().unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows
            .iter()
            .all(|r| r.user_id == Some(USER) && r.username.as_deref() == Some("tester")));
    }

    #[tokio::test]
    async fn the_play_log_gets_one_line_per_queued_track_and_none_for_a_removed_place() {
        let base = test_music_data();
        let logs = Logs::default();
        let script = Arc::new(Probe::new(ScriptedBackend::new()).on_lookup(Box::new({
            let data = base.clone();
            move |l| {
                let data = data.clone();
                let gone = matches!(&l.query, QueryType::Keywords(t) if t == "q2");
                Box::pin(async move {
                    if gone {
                        remove_place(&data, "q2").await;
                    }
                })
            }
        })));
        let data = over(base, &script, 4);
        let replies = FakeReplies::default();
        let (outcome, result) = load_list(
            &replies,
            &7,
            job(&data, queries(4)),
            |metadata, user_id, username| {
                logs.put(Row {
                    metadata,
                    user_id,
                    username,
                });
            },
            || async {},
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 3);
        let mut titles = logs.titles();
        titles.sort();
        assert_eq!(titles, ["q0", "q1", "q3"]);
        let users: Vec<_> = logs.0.lock().unwrap().iter().map(|l| l.user_id).collect();
        assert_eq!(users, [Some(USER); 3]);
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
        let base = test_music_data();
        let script = Arc::new(Probe::new(ScriptedBackend::new()).on_lookup(Box::new({
            let data = base.clone();
            move |l| {
                let data = data.clone();
                let first = matches!(&l.query, QueryType::Keywords(t) if t == "q0");
                Box::pin(async move {
                    if first {
                        remove_place(&data, "q1").await;
                    }
                })
            }
        })));
        let data = over(base, &script, 1);
        let replies = FakeReplies::default();
        let (outcome, result) = load(&data, &replies, 3).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 2);
        assert_eq!(script.asked(), ["q0", "q2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn never_more_than_the_setting_in_flight() {
        let mut scripted = ScriptedBackend::new();
        for i in 0..6 {
            scripted = scripted.delay(&format!("q{i}"), Duration::from_millis(15));
        }
        let script = Arc::new(Probe::new(scripted));
        let data = over(test_music_data(), &script, 2);
        let replies = FakeReplies::default();
        let (outcome, _) = load(&data, &replies, 6).await;
        assert_eq!(outcome.queued, 6);
        assert_eq!(script.max_in_flight.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn nothing_found_is_an_error() {
        let script = Arc::new(Probe::new(
            ScriptedBackend::new()
                .failing("q0")
                .failing("q1")
                .failing("q2"),
        ));
        let data = over(test_music_data(), &script, 4);
        let replies = FakeReplies::default();
        let (outcome, result) = load(&data, &replies, 3).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "None of the tracks could be found"
        );
        assert_eq!(outcome.queued, 0);
        assert_eq!(outcome.missing.len(), 3);
        assert!(entries(&data).is_empty());
    }
}

#[cfg(test)]
mod resolved_next_tests {
    //! `/playnext` with a playlist whose entries are already resolved.
    use super::*;
    use crack_music::music::lookup::ScriptedBackend;
    use crack_music::music::ops::test_support::{test_music_data, GUILD};
    use crack_music::music::play_order::PlayMode;
    use crack_music::music::resolver::Resolver;
    use std::sync::Arc;

    const USER: UserId = UserId::new(9);

    fn entry(id: &str) -> ResolvedTrack<'static> {
        ResolvedTrack::default()
            .with_query(QueryType::VideoLink(format!(
                "https://www.youtube.com/watch?v={id}"
            )))
            .with_metadata(AuxMetadata {
                title: Some(id.to_owned()),
                source_url: Some(format!("https://www.youtube.com/watch?v={id}")),
                ..AuxMetadata::default()
            })
            .with_user_id(USER)
    }

    async fn next(data: &MusicData, ids: &[&str]) -> (ListOutcome, Result<(), CrackedError>) {
        let tracks: Vec<_> = ids.iter().map(|id| entry(id)).collect();
        fill_resolved_next(
            data,
            GUILD,
            Actor::web(USER, "test"),
            USER,
            PlayMode::Linear,
            "a playlist",
            &tracks,
        )
        .await
    }

    fn titles(data: &MusicData) -> Vec<String> {
        data.queues
            .get(GUILD)
            .entries()
            .into_iter()
            .map(|e| e.meta.and_then(|m| m.title).unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn every_entry_is_queued_in_list_order_with_no_lookup() {
        let scripted = Arc::new(ScriptedBackend::new());
        let data = MusicData {
            resolver: Resolver::new(4, scripted.clone()),
            ..test_music_data()
        };
        let (outcome, result) = next(&data, &["one", "two", "three"]).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 3);
        assert_eq!(outcome.total, 3);
        assert!(outcome.missing.is_empty());
        assert_eq!(titles(&data), ["one", "two", "three"]);
        assert!(
            scripted.asked().is_empty(),
            "an entry from the playlist page must not be looked up again: {:?}",
            scripted.asked()
        );
        let owners: Vec<_> = data
            .queues
            .get(GUILD)
            .entries()
            .into_iter()
            .map(|e| e.requester)
            .collect();
        assert!(owners
            .iter()
            .all(|r| *r == Some(Requester::from_stored(USER))));
    }

    #[tokio::test]
    async fn a_second_list_goes_in_whole_right_after_the_current_track() {
        let data = test_music_data();
        let _ = next(&data, &["a1", "a2"]).await;
        let (outcome, result) = next(&data, &["b1", "b2"]).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(outcome.queued, 2);
        assert_eq!(titles(&data), ["a1", "b1", "b2", "a2"]);
    }
}
