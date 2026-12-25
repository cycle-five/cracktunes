// Rust 1.100 reports an `Err(Infallible)` arm as unreachable code. poise's
// prefix parser for a `#[rest]` `String` has one (`String`'s converter cannot
// fail), and the lint lands on `#[poise::command]`, whose generated function
// no attribute on the command can reach, so it is expected for the file.
// Remove this when poise stops generating that arm; clippy will say so.
#![expect(
    unreachable_code,
    reason = "poise::command generates an Err(Infallible) arm for a #[rest] String"
)]

use crate::commands::voice_or_join_author;
use crate::commands::{cmd_check_music, help};
use crate::music::query::{query_type_from_url, ResolvedQuery};
use crate::music::query_modes::QueryModes;
use crate::music::queue::{list_reply_line, queue_track_back, ListOutcome, PlayTrace};
use crate::music::NewQueryType;
use crate::CrackedResult;
use crate::{
    errors::{verify, CrackedError},
    guild::operations::GuildSettingsOperations,
    messaging::cards::QueuedCard,
    messaging::courier,
    messaging::format::{duration_text, escape, http_url, TrackLabel},
    messaging::interface::now_playing_card,
    messaging::messages::{PLAY_REMOVED_WHILE_LOADING, PLAY_UNKNOWN_MODE, TRACK_UNTITLED},
    messaging::placeholder::{discard_on_err, Placeholder},
    messaging::render::{render, RenderCx, Rendered},
    messaging::transport::DiscordTransport,
    messaging::{
        message::CrackedMessage,
        messages::{PLAY_QUEUE, PLAY_TOP},
    },
    music::query::{ListOrder, ListingCap, ListingShortfall},
    poise_ext::ContextExt,
    sources::youtube::build_query_aux_metadata,
    Context, Data, Error,
};
use ::serenity::all::CreateAutocompleteResponse;
use ::serenity::all::{CommandInteraction, Message};
use crack_model::{Card, Footer};
use crack_music::music::guild_queue::{GuildQueue, Place};
use crack_music::music::view::{Playback, QueueEntry, QueueView};
use crack_types::QueryType;
use crack_types::{search_result_to_aux_metadata, Mode, NewAuxMetadata};
use poise::{serenity_prelude as serenity, ReplyHandle};
use std::borrow::Cow;
use std::collections::HashSet;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

/// Get the guild name.
#[poise::command(
    category = "Music",
    prefix_command,
    slash_command,
    guild_only,
    check = "cmd_check_music"
)]
pub async fn get_guild_name_info(ctx: Context<'_>) -> Result<(), Error> {
    let shard_id = ctx.serenity_context().shard_id;
    // The guild's name is the guild's text, not ours: escaped.
    let name = escape(&ctx.partial_guild().await.unwrap().name);
    courier::reply(
        ctx,
        CrackedMessage::Other(format!(
            "The name of this guild is: {}, shard_id: {}",
            name, shard_id
        )),
    )
    .await?;

    Ok(())
}

/// Play a song next
#[poise::command(
    slash_command,
    prefix_command,
    guild_only,
    aliases("next", "pn", "Pn", "insert", "ins", "push"),
    check = "cmd_check_music",
    category = "Music"
)]
pub async fn playnext(
    ctx: Context<'_>,
    #[rest]
    #[description = "song link or search query."]
    query_or_url: String,
) -> Result<(), Error> {
    // Required since v0.52.1. It was optional only while this command also
    // took a file (dropped in v0.3.2); an empty `/playnext` did nothing but
    // resume a paused track, which `/resume` does.
    play_internal(ctx, Mode::Next, None, Some(query_or_url)).await
}

/// Search interactively for a song
#[poise::command(
    slash_command,
    prefix_command,
    guild_only,
    aliases("s", "S"),
    check = "cmd_check_music",
    category = "Music"
)]
pub async fn search(
    ctx: Context<'_>,
    #[rest]
    #[description = "search query."]
    query: String,
) -> Result<(), Error> {
    play_internal(ctx, Mode::Search, None, Some(query)).await
}

use crack_testing::{query_from_label, suggestion2};

/// Autocomplete to suggest a search query.
pub async fn autocomplete<'a>(
    _ctx: poise::ApplicationContext<'_, Data, Error>,
    searching: &'a str,
) -> CreateAutocompleteResponse<'a> {
    // let choices = match suggestion2(searching).await {
    //     Ok(x) => {
    //         let choices = x.iter().map(|choice| choice).collect();
    //         choices
    //     },
    //     Err(e) => {
    //         tracing::error!("Error getting suggestions: {:?}", e);
    //         vec![]
    //     },
    // };
    let started = std::time::Instant::now();
    let choices = suggestion2(searching).await.unwrap_or_default();
    crack_metrics::autocomplete_finished(started.elapsed());
    let res = CreateAutocompleteResponse::new();
    res.set_choices(Cow::Owned(choices.clone()))
}

/// Play a song.
#[poise::command(
    slash_command,
    prefix_command,
    guild_only,
    aliases("p", "P"),
    check = "cmd_check_music",
    category = "Music"
)]
pub async fn play(
    ctx: Context<'_>,
    #[rest]
    #[description = "song link or search query."]
    #[autocomplete = "autocomplete"]
    query: String,
) -> Result<(), Error> {
    // 🔑 Before anything else reads it: Discord can submit a suggestion's
    // label ("Title (02:53)") in place of the link behind it, and a search for
    // that label finds nothing. `query_from_label` gives back the link we
    // suggested it for, or failing that the label without its duration.
    let query = query_from_label(&query);
    // Split off the first part of the query for
    let query = query.split("~").next().unwrap_or_default().to_string();
    play_internal(ctx, Mode::End, None, Some(query)).await
}

/// Play a song with more options
#[poise::command(
    category = "Music",
    slash_command,
    prefix_command,
    guild_only,
    aliases("opt"),
    check = "cmd_check_music"
)]
pub async fn optplay(
    ctx: Context<'_>,
    #[flag]
    #[description = "Show help menu."]
    help: bool,
    #[description = "Play mode"] mode: Option<String>,
    #[description = "File to play."] file: Option<serenity::Attachment>,
    #[description = "song link or search query."] query_or_url: Option<String>,
) -> Result<(), Error> {
    if help {
        return help::wrapper(ctx).await;
    }
    let (mode, query) = optplay_request(mode, query_or_url, ctx.is_prefix())?;
    play_internal(ctx, mode, file, query).await
}

/// What an `/optplay` asks for: its mode and its query.
///
/// A slash command names its options, so an unknown mode is refused. A prefix
/// command only has words in a row: a first word that is no mode is the start
/// of the query (`optplay allentown`).
///
/// # Errors
/// The mode option of a slash command names no mode.
fn optplay_request(
    mode: Option<String>,
    query: Option<String>,
    is_prefix: bool,
) -> Result<(Mode, Option<String>), CrackedError> {
    let Some(word) = mode.filter(|m| !m.trim().is_empty()) else {
        return Ok((Mode::End, query));
    };
    match Mode::parse(&word) {
        Some(mode) => Ok((mode, query)),
        None if is_prefix => {
            let words = match query {
                Some(rest) => format!("{word} {rest}"),
                None => word,
            };
            Ok((Mode::End, Some(words)))
        },
        None => Err(CrackedError::Other(PLAY_UNKNOWN_MODE)),
    }
}

/// The query as it is looked up, or `None` when there is none: absent, or
/// only blanks. An option name typed into the text is dropped.
fn query_text(query: Option<String>) -> Option<String> {
    let text = query?.replace("query_or_url:", "").trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The order `mode` queues a list in.
fn list_order(mode: Mode) -> ListOrder {
    match mode {
        Mode::Reverse => ListOrder::Reversed,
        Mode::Shuffle => ListOrder::Shuffled,
        Mode::End
        | Mode::Next
        | Mode::All
        | Mode::Search
        | Mode::DownloadMKV
        | Mode::DownloadMP3 => ListOrder::AsListed,
    }
}

/// Play a local file.
#[poise::command(
    slash_command,
    prefix_command,
    guild_only,
    category = "Music",
    check = "cmd_check_music"
)]
pub async fn playfile(
    ctx: Context<'_>,
    #[flag]
    #[description = "Show help menu."]
    help: bool,
    #[description = "File to play."] file: serenity::Attachment,
) -> Result<(), Error> {
    if help {
        return help::wrapper(ctx).await;
    }
    play_internal(ctx, Mode::End, Some(file), None).await
}

// `enqueue_resolved_tracks` (called `handler.enqueue_input(...)` directly,
// bypassing the guard funnel) was removed here: one of its call sites was
// already commented out (below) and the other (the old play-next list path)
// has since been deleted; and being `pub` it never tripped `dead_code`, so it sat as an unguarded
// public escape hatch of exactly the class this funnel exists to close. Use
// `enqueue_resolved_tracks_back` instead if this is ever needed again.

// /// Pushes a track to the front of the queue, after readying it.
// pub async fn queue_track_ready_front(
//     call: &Arc<Mutex<Call>>,
//     ready_track: TrackReadyData,
// ) -> Result<Vec<..>, CrackedError> {
//     let mut handler = call.lock().await;
//     let track_handle = handler.enqueue_input(ready_track.source).await;
//     let new_q = handler.queue().current_queue();
//     // Zeroth index: Currently playing track
//     // First index: Current next track
//     // Second index onward: Tracks to be played, we get in here most likely,
//     // but if we're in one of the first two we don't want to do anything.
//     if new_q.len() >= 3 {
//         //return Ok(new_q);
//         handler.queue().modify_queue(|queue| {
//             let back = queue.pop_back().unwrap();
//             queue.insert(1, back);
//         });
//     }

//     drop(handler);
//     let mut map = track_handle.typemap().write().await;
//     map.insert::<NewAuxMetadata>(ready_track.metadata.clone());
//     map.insert::<RequestingUser>(RequestingUser::UserId(
//         ready_track.user_id.unwrap_or(UserId::new(1)),
//     ));
//     drop(map);
//     Ok(new_q)
// }

/// Play a youtube playlist.
///
/// Switched off (not in the command list) since v0.58.1: it fetched the
/// playlist, queued nothing and replied with an empty card. `/play` takes a
/// YouTube playlist link.
#[tracing::instrument(skip(ctx))]
#[poise::command(
    slash_command,
    prefix_command,
    guild_only,
    category = "Music",
    check = "cmd_check_music"
)]
pub async fn playytplaylist(
    ctx: Context<'_>,
    #[rest]
    #[description = "Playlist URL."]
    query: String,
) -> Result<(), Error> {
    ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // Refused before joining voice: only a YouTube playlist link is fetched.
    let query =
        crack_types::canonical_youtube_playlist_url(&query).ok_or(CrackedError::InvalidPlaylist)?;
    let crack_client = ctx.data().ct_client.clone();
    // This retrieves the call that the bot is connected to or joins the author's channel.
    // We error hear if the bot can't join the channel, or if the author isn't in a channel,
    // or the bot is in another channel, etc. So this should happen first.
    voice_or_join_author(ctx).await?;
    // This gets the metadata for all the tracks in the playlist.
    // At this point we should have enough information to determine if any of the tracks
    // aren't allowed or able to be played (possibly?) and display the who list of them.
    let _tracks = crack_client.resolve_playlist(&query).await?;
    // Nothing ever filled the client's internal queue, so this list was always empty.
    let yt_playlist_str = playlist_display(std::iter::empty());
    tracing::warn!("yt_playlist_str: {}", yt_playlist_str);
    courier::reply(ctx, CrackedMessage::Other(yt_playlist_str)).await?;
    // This enqueues the tracks into the internal queue for the bot.
    //let _ = enqueue_resolved_tracks(call, tracks).await;
    courier::reply(ctx, CrackedMessage::PlaylistQueued).await?;
    Ok(())
}

/// The "Queuing..." progress line. The query is built from third-party
/// metadata, so it is escaped.
fn queuing_text(query: &str) -> String {
    format!("Queuing... {}", escape(query))
}

/// One playlist entry as `[title](url) • `3:21``. The title is third-party
/// text and is escaped; a URL that is not http(s) is dropped rather than
/// linked, and parentheses in it cannot end the link early. The length reads
/// as everywhere else (`m:ss`), and is left out when unknown, never `00:00`.
fn playlist_line(title: &str, url: &str, duration: Option<Duration>) -> String {
    let title = match title.trim() {
        "" => TRACK_UNTITLED.to_owned(),
        t => escape(t),
    };
    let length = duration_text(duration)
        .map(|d| format!(" • `{d}`"))
        .unwrap_or_default();
    match http_url(Some(url)) {
        Some(url) => {
            let target = url.as_str().replace('(', "%28").replace(')', "%29");
            format!("[{title}]({target}){length}")
        },
        None => format!("{title}{length}"),
    }
}

/// The playlist display: one [`playlist_line`] per `(title, url, duration)`.
fn playlist_display(entries: impl Iterator<Item = (String, String, Option<Duration>)>) -> String {
    entries
        .map(|(title, url, duration)| playlist_line(&title, &url, duration))
        .collect::<Vec<_>>()
        .join("\n")
}

use crate::commands::resume_internal;
use crate::messaging::interface as msg_int;
use crate::music::perms::TextPerms;
use crate::poise_ext::PoiseContextExt;

/// The note appended to a play reply when the bot cannot fully use the text
/// channel. `None` means say nothing — either everything is granted, or the
/// cache could not tell us, and a false warning is worse than silence.
///
/// This is a note on a reply that was being sent anyway, never a message of
/// its own: it costs nothing extra, stays next to the action that prompted
/// it, and disappears the moment the permission is granted, with no state to
/// keep and nothing to expire.
fn degraded_notice(text: Option<&TextPerms>) -> Option<String> {
    let text = text?;
    if text.is_whole() {
        return None;
    }
    Some(format!(
        "⚠️ Missing **{}** here — I won't post now-playing. `/diagnose` for detail.",
        text.missing()
    ))
}

/// Where the note has to ride to actually be seen.
///
/// 🪤 An embed field is invisible in exactly the case that needs it most. On a
/// prefix `r!play` in a channel without `EMBED_LINKS`, Discord strips the
/// embed from the message — and takes "Missing **Embed Links** here" with it.
/// The one reader who needs that sentence is the only one who never gets it.
/// Message content is not stripped, so that is where the note goes whenever
/// `EMBED_LINKS` is among the missing set.
///
/// Slash commands are not affected (interaction responses bypass the
/// channel's permission check), but the note is routed the same way for both:
/// one rule, and the surviving delivery is correct everywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NoticeDelivery {
    /// Embeds render here, so the note rides as a field on the reply's embed,
    /// next to the queue entry it qualifies.
    Field(String),
    /// `EMBED_LINKS` is missing, so the embed may never be shown. The note
    /// goes in the message content, which always survives.
    Content(String),
}

/// Route [`degraded_notice`] to a delivery that will actually be seen.
fn degraded_delivery(text: Option<&TextPerms>) -> Option<NoticeDelivery> {
    let note = degraded_notice(text)?;
    // `text` is Some here: degraded_notice returned a note.
    if text.is_some_and(|t| !t.embed()) {
        Some(NoticeDelivery::Content(note))
    } else {
        Some(NoticeDelivery::Field(note))
    }
}

/// The play reply for a track that is playing now.
fn now_playing(entry: &QueueEntry, playback: Option<Playback>) -> CrackedMessage {
    CrackedMessage::NowPlayingCard(Box::new(now_playing_card(entry, playback)))
}

/// The play reply for `track`, just queued with `wait` ahead of it.
fn queued(author: &'static str, track: &QueueEntry, wait: Option<Duration>) -> CrackedMessage {
    let metadata = track.meta.clone().unwrap_or_default();
    CrackedMessage::Queued(Box::new(QueuedCard {
        author,
        label: TrackLabel::from_metadata(&metadata),
        thumbnail: metadata.thumbnail,
        wait,
    }))
}

/// The reply to an interactive search over an empty queue.
fn empty_queue_card() -> Card {
    Card {
        description: Some("No tracks in queue!".to_string()),
        footer: Some(Footer {
            text: "No tracks in queue!".to_string(),
            icon_url: None,
        }),
        ..Card::default()
    }
}

/// What the play reply says: the track queued and when it plays, the
/// playlist queued (in words, never its variant name), or what is playing.
///
/// `queued` is the id this command added and where it asked to go (`Next`
/// keeps the "top" label, `Back` the "queue" one), `None` for a playlist or
/// a search.
/// The card is "Now playing" when that id is the front of the queue, and
/// "Queued" with the wait ahead of it otherwise. An id no longer in the queue
/// (a skip got there first) says what is playing.
///
/// `playback` is asked only by the branches that use it: a playlist or empty
/// queue reply must not wait on the driver.
pub async fn build_play_message(
    queue: &QueueView,
    playback: impl AsyncFnOnce() -> Option<Playback>,
    queued: Option<(Uuid, Place)>,
    query_type: NewQueryType,
) -> CrackedMessage {
    let Some(front) = queue.current() else {
        tracing::warn!("No tracks in queue, this only happens when an interactive search is done with an empty queue.");
        return CrackedMessage::Card(Box::new(empty_queue_card()));
    };
    let NewQueryType(query_type) = query_type;
    match queued {
        Some((id, _)) if id != front.id => match queue.entries.iter().find(|e| e.id == id) {
            Some(track) => {
                let wait = time_until(queue, playback().await, id);
                let author = match queued {
                    Some((_, Place::Next)) => PLAY_TOP,
                    _ => PLAY_QUEUE,
                };
                self::queued(author, track, wait)
            },
            None => now_playing(front, playback().await),
        },
        Some(_) => now_playing(front, playback().await),
        None if queue.len() > 1
            && matches!(
                query_type,
                QueryType::PlaylistLink(_) | QueryType::KeywordList(_)
            ) =>
        {
            CrackedMessage::PlaylistQueued
        },
        None => now_playing(front, playback().await),
    }
}

/// The whole play reply: the message, plus the permission note where it will
/// actually be seen.
///
/// 🪤 One [`Rendered`], content and embed together, on purpose. The
/// `Content` note exists precisely because a channel without `EMBED_LINKS`
/// never shows the embed; carrying both in one value means no caller can
/// deliver the embed and drop the note.
pub async fn build_play_reply(
    queue: &QueueView,
    playback: impl AsyncFnOnce() -> Option<Playback>,
    queued: Option<(Uuid, Place)>,
    query_type: NewQueryType,
    text: Option<&TextPerms>,
) -> Rendered {
    let msg = build_play_message(queue, playback, queued, query_type).await;
    with_notice(render(&msg, &RenderCx::now()), degraded_delivery(text))
}

/// The reply for a `/play` of a list: how many tracks are queued and which
/// were not found, with the same permission note as any play reply.
fn list_reply(list: &ListOutcome, text: Option<&TextPerms>) -> Rendered {
    let msg = CrackedMessage::Other(list_reply_line(list));
    with_notice(render(&msg, &RenderCx::now()), degraded_delivery(text))
}

/// `out` with the permission note added where [`NoticeDelivery`] says.
fn with_notice(mut out: Rendered, notice: Option<NoticeDelivery>) -> Rendered {
    match notice {
        Some(NoticeDelivery::Field(note)) => match out.cards.first_mut() {
            Some(card) => {
                card.fields.push(crack_model::Field {
                    name: "⚠️ Limited permissions".into(),
                    value: note,
                    inline: false,
                });
                out
            },
            // Every play reply is an embed; were one not, the note still rides.
            None => out.with_content(note),
        },
        // The embed is kept for whoever can see it; the note rides outside
        // it, because Discord strips the embed in exactly this channel.
        Some(NoticeDelivery::Content(note)) => out.with_content(note),
        None => out,
    }
}

/// Whether the now-playing status follows a `/play`'s reply.
///
/// A single track posts it when the entry it filled is the current entry; a
/// track removed before it loaded posts nothing. Playlists and searches add no
/// single entry, and post it when they started a song in an idle bot.
fn post_status(
    queued: Option<Uuid>,
    removed: bool,
    queue_now: &QueueView,
    was_empty: bool,
) -> bool {
    match queued {
        Some(id) => queue_now
            .entries
            .first()
            .is_some_and(|front| front.id == id),
        None if removed => false,
        None => crate::messaging::status::play_started_song(was_empty, queue_now.len()),
    }
}

/// What `/play` knows once its placeholder has become the reply.
struct FilledReply {
    shortfall: Option<ListingShortfall>,
    /// Set when a listing was cut to `playlist_limit`.
    cap: Option<ListingCap>,
    /// Whether the now-playing status follows the reply.
    post_status: bool,
    /// Whether `match_mode` put a track in the queue.
    outcome: PlayOutcome,
    after_query_type: std::time::Instant,
    after_move_on: std::time::Instant,
    after_refetch_queue: std::time::Instant,
    after_embed: std::time::Instant,
}

/// Everything fallible between sending `/play`'s placeholder and editing it
/// into the reply (#494). 🔑 It ends AT the edit: once that succeeds the
/// placeholder is the reply, and nothing after it may take it down.
async fn fill_search_reply(
    ctx: Context<'_>,
    url: &str,
    file: Option<serenity::Attachment>,
    mode: Mode,
    search_msg: &ReplyHandle<'_>,
    watch: &mut QueueWatch,
) -> Result<FilledReply, Error> {
    // determine whether this is a link or a query string
    let query_type = query_type_from_url(ctx, url, file).await?;

    // FIXME: Decide whether we're using this everywhere, or not.
    // Don't like the inconsistency.
    let resolved = verify(
        query_type,
        CrackedError::Other("Something went wrong while parsing your query!"),
    )?;
    // The shortfall travels beside the query so it can be reported *after* the
    // queue reply, once there is something to report it against.
    let ResolvedQuery {
        query: query_type,
        shortfall,
        cap,
    } = resolved;

    tracing::warn!("query_type: {:?}", query_type);

    let after_query_type = std::time::Instant::now();

    // Read before anything below enqueues into it, so a playlist (or any
    // multi-track result) landing in an idle bot is still recognized as
    // having started a song -- not just a `/play` that queued exactly one.
    // And no earlier: resolving the query above takes seconds, and a track
    // that ended in that window would leave the new song under "Finished".
    let queue = ctx
        .data()
        .queue(ctx.guild_id().ok_or(CrackedError::NoGuildId)?);
    let was_empty = {
        let before = queue.view().await;
        watch.before = Some(before.ids());
        before.is_empty()
    };

    // FIXME: Super hacky, fix this shit.
    // This is actually where the track gets queued into the internal queue, it's the main work function.
    match_mode(
        ctx,
        mode,
        query_type.clone(),
        search_msg.clone(),
        &mut watch.trace,
    )
    .await?;

    let after_move_on = std::time::Instant::now();

    // refetch the queue after modification
    // FIXME: I'm beginning to think that this walking of the queue is what's causing the performance issues.
    // let handler = call.lock().await;
    // let queue = handler.queue().current_queue();
    // drop(handler);
    let queue_now = queue.view().await;

    let after_refetch_queue = std::time::Instant::now();

    // This makes sense, we're getting the final response to the user based on whether
    // the song / playlist was queued first, last, or is now playing.
    // Ah! Also, sometimes after a long queue process the now playing message says that it's already
    // X seconds into the song, so this is definitely after the section of the code that
    // takes a long time.
    let text_perms = ctx.guild_id().and_then(|gid| {
        crate::music::perms::resolve(ctx.cache(), gid, ctx.channel_id(), ctx.author().id)
            .map(|p| p.text)
    });
    // The track this command added is the one it reserved: known by id, not
    // found by what is new. A playlist or a search adds no single track the
    // reply is about.
    let queued_id = watch.trace.queued;
    let reply = if watch.trace.removed {
        render(
            &CrackedMessage::Other(PLAY_REMOVED_WHILE_LOADING.to_string()),
            &RenderCx::now(),
        )
    } else if let Some(list) = &watch.trace.list {
        list_reply(list, text_perms.as_ref())
    } else {
        build_play_reply(
            &queue_now,
            async || match queue_now.entries.first() {
                // The first entry's own state, even if a skip has since moved on.
                Some(first) => queue.playback_of(first.id).await,
                None => None,
            },
            queued_id,
            query_type,
            text_perms.as_ref(),
        )
        .await
    };
    let post_status = post_status(
        queued_id.map(|(id, _)| id),
        watch.trace.removed,
        &queue_now,
        was_empty,
    );

    let after_embed = std::time::Instant::now();

    courier::edit_rendered(ctx, search_msg, reply).await?;

    Ok(FilledReply {
        shortfall,
        cap,
        post_status,
        outcome: play_outcome(
            &watch.trace,
            watch.before.as_ref().unwrap_or(&HashSet::new()),
            &queue_now.ids(),
        ),
        after_query_type,
        after_move_on,
        after_refetch_queue,
        after_embed,
    })
}

/// Did a `/play` put anything in the queue?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayOutcome {
    Queued,
    NothingQueued,
}

/// `Queued` when any track is in the queue now that was not in it before.
/// By id, not by length: a track that ends while the query resolves would
/// hide an add from a length comparison.
pub fn queued_outcome(before: &HashSet<Uuid>, after: &HashSet<Uuid>) -> PlayOutcome {
    if after.iter().any(|id| !before.contains(id)) {
        PlayOutcome::Queued
    } else {
        PlayOutcome::NothingQueued
    }
}

/// What a `/play` queued. The single-track path knows exactly: its place was
/// removed (nothing queued, whatever else landed meanwhile) or filled. A list
/// knows how many of its places were filled. Only a path that reserved nothing
/// falls back to the id diff.
pub fn play_outcome(
    trace: &PlayTrace,
    before: &HashSet<Uuid>,
    after: &HashSet<Uuid>,
) -> PlayOutcome {
    if trace.removed {
        PlayOutcome::NothingQueued
    } else if trace.queued.is_some() {
        PlayOutcome::Queued
    } else if let Some(list) = &trace.list {
        // A list's own places are in the queue while they load, so the id
        // diff would say "queued" for a list where nothing was found.
        if list.queued > 0 {
            PlayOutcome::Queued
        } else {
            PlayOutcome::NothingQueued
        }
    } else {
        queued_outcome(before, after)
    }
}

/// What `play_core` saw of the queue, kept outside its body so a late error
/// can still say whether anything was queued.
#[derive(Default)]
pub struct QueueWatch {
    queue: Option<Arc<GuildQueue>>,
    /// The track ids just before `match_mode` ran.
    before: Option<HashSet<Uuid>>,
    /// What the single-track path reserved, and whether it was removed.
    trace: PlayTrace,
}

impl QueueWatch {
    /// Whether the queue holds a track it did not hold before `match_mode`.
    async fn outcome(&self) -> PlayOutcome {
        match (&self.queue, &self.before) {
            (Some(queue), Some(before)) => {
                let now = queue.view().await.ids();
                play_outcome(&self.trace, before, &now)
            },
            _ => PlayOutcome::NothingQueued,
        }
    }
}

/// A `/play` that failed, and whether it had queued anything first.
pub struct PlayError {
    pub outcome: PlayOutcome,
    pub err: Error,
}

/// What a paid play does with its charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    Keep,
    Refund,
}

/// A paid play keeps its charge when something was queued, even if an error
/// came after; a play that queued nothing is refunded.
pub fn play_settlement(r: &Result<PlayOutcome, PlayError>) -> Settlement {
    let outcome = match r {
        Ok(outcome) => *outcome,
        Err(failed) => failed.outcome,
    };
    match outcome {
        PlayOutcome::Queued => Settlement::Keep,
        PlayOutcome::NothingQueued => Settlement::Refund,
    }
}

/// Does the actual playing of the song, all the other commands use this.
pub async fn play_internal(
    ctx: Context<'_>,
    mode: Mode,
    file: Option<serenity::Attachment>,
    query_or_url: Option<String>,
) -> Result<(), Error> {
    play_core(ctx, mode, file, query_or_url)
        .await
        .map(|_| ())
        .map_err(|failed| failed.err)
}

/// [`play_internal`]'s body, saying whether it queued anything: the paid
/// shop plays settle their charge on it.
//#[tracing::instrument(skip(ctx))]
pub async fn play_core(
    ctx: Context<'_>,
    mode: Mode,
    file: Option<serenity::Attachment>,
    query_or_url: Option<String>,
) -> Result<PlayOutcome, PlayError> {
    let mut watch = QueueWatch::default();
    match play_body(ctx, mode, file, query_or_url, &mut watch).await {
        Ok(outcome) => Ok(outcome),
        Err(err) => Err(PlayError {
            outcome: watch.outcome().await,
            err,
        }),
    }
}

async fn play_body(
    ctx: Context<'_>,
    mode: Mode,
    file: Option<serenity::Attachment>,
    query_or_url: Option<String>,
    watch: &mut QueueWatch,
) -> Result<PlayOutcome, Error> {
    // FIXME: This should be generalized.
    // Get current time for timing purposes.

    let _start = std::time::Instant::now();

    let is_prefix = ctx.is_prefix();

    // `ephemeral_replies` decides whether this reply -- and the edit that turns
    // it into the result -- is seen by its author alone.
    //
    // 🪤 Discord fixes a response's visibility when the response is CREATED,
    // and ignores `ephemeral` on an edit. `do_join` defers publicly, so the
    // choice has to be made here, before the paused/`NoQuery` replies and
    // before the join, or the reply stays public (#535). poise's defer is
    // idempotent, so `do_join`'s later one is then a no-op. A prefix command
    // is never private (`reply_privately`) and poise's defer ignores it too.
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let private = crate::messaging::status::reply_privately(
        ctx.data().get_ephemeral_replies(guild_id).await,
        is_prefix,
    );
    if private {
        ctx.defer_ephemeral().await?;
    }

    let query = query_text(query_or_url);

    // The file's link when there is one, else the query.
    let Some(url) = file.as_ref().map(|f| f.url.to_string()).or(query) else {
        if ctx.is_paused().await.unwrap_or_default() {
            resume_internal(ctx).await?;
            return Ok(PlayOutcome::NothingQueued);
        }
        // An error, so red, as every rendered error is.
        courier::reply(ctx, CrackedMessage::from(CrackedError::NoQuery)).await?;
        return Ok(PlayOutcome::NothingQueued);
    };

    let _after_msg_parse = std::time::Instant::now();

    let url = url.as_str();

    tracing::warn!(target: "PLAY", "url: {}", url);

    voice_or_join_author(ctx).await?;
    watch.queue = Some(ctx.data().queue(guild_id));

    let _after_call = std::time::Instant::now();

    let search_msg = msg_int::send_search_message_as(&ctx, private).await?;
    //tracing::debug!("search response msg: {:?}", search_msg.message());

    // 🔑 #494: nothing fallible between this send and `discard_on_err`.
    // Everything that can fail before the placeholder becomes the reply lives
    // in `fill_search_reply`, and its error takes the placeholder down with it.
    let FilledReply {
        shortfall,
        cap,
        post_status,
        outcome,
        after_query_type: _after_query_type,
        after_move_on: _after_move_on,
        after_refetch_queue: _after_refetch_queue,
        after_embed: _after_embed,
    } = discard_on_err(
        &Placeholder {
            ctx,
            handle: &search_msg,
        },
        fill_search_reply(ctx, url, file, mode, &search_msg, watch).await,
    )
    .await?;

    // A partial listing is a success with something missing, so it is said
    // after the queue embed rather than instead of it: the recovered tracks are
    // already queued and playing, and this is the footnote. Silent when the
    // listing was whole, which is the overwhelming majority of the time.
    let mut footnote = None;
    if let Some(short) = shortfall {
        tracing::warn!(
            "spotify: partial listing served -- {} of {} seen, {} missing",
            short.seen,
            short.declared,
            short.missing
        );
        // The guild's ephemeral choice: the footnote to an ephemeral result
        // must not land as a visible message.
        let msg = CrackedMessage::SpotifyListingShort {
            seen: short.seen,
            declared: short.declared,
            missing: short.missing,
        };
        footnote = Some(courier::reply_as(ctx, msg, private).await?);
    }
    // A listing cut to `playlist_limit` is said the same way, and for the same
    // reason: what was queued is playing, this says what was left out.
    if let Some(cap) = cap {
        let msg = CrackedMessage::ListingCapped {
            kept: cap.kept,
            total: cap.total,
        };
        footnote = Some(courier::reply_as(ctx, msg, private).await?);
    }

    // A `/play` that started a song is a now-playing moment. The status follows
    // the reply, so a visible reply ends up directly above it.
    if post_status {
        // The floor is the newest visible reply -- the footnote if one was
        // sent, else the search reply edited into the result -- because its
        // gateway echo may not have reached the cache yet. An ephemeral reply
        // is not a channel message and must not move the status.
        let after = if private {
            None
        } else {
            crate::messaging::courier::locate(ctx, footnote.as_ref().unwrap_or(&search_msg)).await
        };
        let serenity_ctx = ctx.serenity_context();
        crate::messaging::status::show_now_playing_after(
            &ctx.data(),
            serenity_ctx.http.clone(),
            serenity_ctx.cache.clone(),
            guild_id,
            after,
        )
        .await;
    }

    // [Manage Messages]: Permissions::MANAGE_MESSAGES
    // I think this does different things based on prefix or not?
    // if !is_prefix {
    //     match search_msg.delete(&ctx).await {
    //         Ok(_) => {},
    //         Err(e) => {
    //             tracing::error!("Error deleting search message: {:?}", e);
    //         },
    //     }
    // }

    let _after_edit_embed = std::time::Instant::now();

    tracing::warn!(
        r#"
        after_msg_parse: {:?}
        after_call: {:?} (+{:?})
        after_query_type: {:?} (+{:?})
        after_move_on: {:?} (+{:?})
        after_refetch_queue: {:?} (+{:?})
        after_embed: {:?} (+{:?})
        after_edit_embed: {:?} (+{:?})"#,
        _after_msg_parse.duration_since(_start),
        _after_call.duration_since(_start),
        _after_call.duration_since(_after_msg_parse),
        _after_query_type.duration_since(_start),
        _after_query_type.duration_since(_after_call),
        _after_move_on.duration_since(_start),
        _after_move_on.duration_since(_after_query_type),
        _after_refetch_queue.duration_since(_start),
        _after_refetch_queue.duration_since(_after_move_on),
        _after_embed.duration_since(_start),
        _after_embed.duration_since(_after_refetch_queue),
        _after_edit_embed.duration_since(_start),
        _after_edit_embed.duration_since(_after_embed),
    );
    Ok(outcome)
}
pub enum MessageOrInteraction {
    Message(Message),
    Interaction(CommandInteraction),
}

pub async fn get_user_message_if_prefix(ctx: Context<'_>) -> MessageOrInteraction {
    match ctx {
        Context::Prefix(ctx) => MessageOrInteraction::Message(ctx.msg.clone()),
        Context::Application(ctx) => MessageOrInteraction::Interaction(ctx.interaction.clone()),
    }
}

/// This function takes a [`NewQueryType`] and resolves it to zero or more tracks in [`Vec<Track>`].
pub async fn resolve_query_to_tracks(
    ctx: Context<'_>,
    query_type: NewQueryType,
) -> CrackedResult<Vec<crate::music::queue::QueuedTrack>> {
    let client = ctx.data().ct_client.clone();
    let NewQueryType(query_type) = query_type;
    let tracks = client.resolve_query_to_tracks(query_type.clone()).await?;
    //let tracks = client.resolve_track(query_type).await?;
    let mut track_handles = Vec::new();
    for track in tracks.iter() {
        // Through `build_track`, not a third copy of it -- see the note there.
        track_handles.push(crate::music::queue::build_track(track, &client.req_client)?);
    }
    Ok(track_handles)
}

/// This is what actually does the majority of the work of the function.
/// It finds the track that the user wants to play and then actually
/// does the process of queuing it. This needs to be optimized.
async fn match_mode(
    ctx: Context<'_>,
    mode: Mode,
    query_type: NewQueryType,
    //search_msg: &'a mut ReplyHandle<'a>,
    search_msg: ReplyHandle<'_>,
    trace: &mut PlayTrace,
) -> CrackedResult<()> {
    tracing::info!("mode: {:?}", mode);

    // ctx.data().ct_client.resolve_query(&query_type).await?;

    // let ctx = Arc::new(ctx.clone());
    match mode {
        Mode::Search => {
            let res = query_type.mode_search(ctx, &search_msg, trace).await?;
            if res.is_empty() {
                Err(CrackedError::Other("No results found!"))
            } else {
                Ok(())
            }
        },
        Mode::DownloadMKV => query_type.mode_download(ctx, false).await.map(|_| ()),
        Mode::DownloadMP3 => query_type.mode_download(ctx, true).await.map(|_| ()),
        Mode::Next => {
            query_type
                .mode_queue(ctx, Place::Next, list_order(mode), &search_msg, trace)
                .await
        },
        Mode::End | Mode::All | Mode::Reverse | Mode::Shuffle => {
            query_type
                .mode_queue(ctx, Place::Back, list_order(mode), &search_msg, trace)
                .await
        },
    }
}

/// How long until entry `id` plays: what is left of the one playing, plus the
/// length of each entry listed before `id`. `None` when `id` is not queued, or
/// when any length that counts is unknown (a live stream, a track nothing
/// measured, one that rounds to zero): an estimate built on a guess is worse
/// than none.
///
/// 🔑 `queue.entries` is in play order, so "before" is what plays before, in
/// either mode. 🪤 A pending entry has no length yet and counts as zero, so
/// while places are held ahead of it the estimate is the least it can be.
fn time_until(queue: &QueueView, playback: Option<Playback>, id: Uuid) -> Option<Duration> {
    let at = queue.entries.iter().position(|e| e.id == id)?;
    if at == 0 {
        return Some(Duration::ZERO);
    }
    let known = |e: &QueueEntry| {
        if e.pending {
            return Some(Duration::ZERO);
        }
        e.duration().filter(|d| d.as_secs() > 0)
    };
    // `None`: a driver that does not answer reads as "just started".
    let elapsed = playback.map_or(Duration::ZERO, |p| p.position);
    let mut wait = known(&queue.entries[0])?.saturating_sub(elapsed);
    for entry in &queue.entries[1..at] {
        wait = wait.checked_add(known(entry)?)?;
    }
    Some(wait)
}

use crate::sources::rusty_ytdl::RequestOptionsBuilder;
use rusty_ytdl::search::YouTube;
/// Add tracks to the queue from aux_metadata.
pub async fn queue_aux_metadata(
    ctx: Context<'_>,
    aux_metadata: &[NewAuxMetadata],
    msg: Message,
) -> CrackedResult<()> {
    // use crate::http_utils;

    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let search_results = aux_metadata;

    let client = &ctx.data().http_client;
    ctx.data()
        .voices
        .of(guild_id)
        .channel()
        .await
        .ok_or(CrackedError::NotConnected)?;

    let req = RequestOptionsBuilder::new()
        .set_client(client.clone())
        .build();
    let rusty_ytdl = YouTube::new_with_options(&req)?;
    let transport = DiscordTransport::of(ctx.serenity_context());
    for metadata in search_results {
        let source_url = metadata.metadata().source_url.as_ref();
        let metadata_final = if source_url.is_none() || source_url.unwrap().is_empty() {
            let search_query = build_query_aux_metadata(metadata.metadata());
            let _ = courier::edit_rendered_message(
                &transport,
                msg.channel_id,
                msg.id,
                Rendered::text(queuing_text(&search_query)),
            )
            .await;

            let res = rusty_ytdl
                .search_one(crack_types::search_text(&search_query), None)
                .await?;
            let res = res.ok_or(CrackedError::Other("No results found"))?;
            let new_aux_metadata = search_result_to_aux_metadata(&res);

            NewAuxMetadata(new_aux_metadata)
        } else {
            metadata.clone()
        };

        let query_type = QueryType::VideoLink(
            metadata_final
                .metadata()
                .source_url
                .as_ref()
                .cloned()
                .expect("source_url does not exist"),
        );
        let _ = queue_track_back(ctx, &query_type).await?;
    }

    crate::messaging::queue_panel::redraw(
        &ctx.data(),
        std::sync::Arc::new(crate::messaging::transport::DiscordTransport::of(
            ctx.serenity_context(),
        )),
        guild_id,
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod degraded_perms_notice_tests {
    use super::*;
    use crate::music::perms::{TextKind, TextPerms, TEXT_REQUIRED};
    use poise::serenity_prelude::all::{GenericChannelId, Permissions};

    fn perms(granted: Permissions) -> TextPerms {
        TextPerms {
            channel: GenericChannelId::new(1),
            granted,
            kind: TextKind::Channel,
        }
    }

    #[test]
    fn whole_text_perms_add_no_notice() {
        let note = degraded_notice(Some(&perms(TEXT_REQUIRED)));
        assert!(
            note.is_none(),
            "a guild with every permission must see nothing: {note:?}"
        );
    }

    #[test]
    fn absent_perms_add_no_notice() {
        // `resolve` returned None (cache miss). Fail open: say nothing.
        assert!(degraded_notice(None).is_none());
    }

    #[test]
    fn a_missing_embed_links_is_named_in_the_notice() {
        let note = degraded_notice(Some(&perms(TEXT_REQUIRED - Permissions::EMBED_LINKS)))
            .expect("degraded perms must produce a notice");
        assert!(note.contains("Embed Links"), "got {note}");
        assert!(
            note.contains("/diagnose"),
            "the notice must point at the diagnostic: {note}"
        );
    }

    #[test]
    fn several_missing_permissions_are_all_named() {
        let note = degraded_notice(Some(&perms(Permissions::VIEW_CHANNEL)))
            .expect("degraded perms must produce a notice");
        assert!(note.contains("Send Messages"), "got {note}");
        assert!(note.contains("Embed Links"), "got {note}");
    }

    #[test]
    fn a_missing_embed_links_is_delivered_as_content_not_as_an_embed_field() {
        // 🪤 The one case where an embed field is invisible. On a prefix
        // `r!play` Discord strips the embed from a message in a channel
        // without EMBED_LINKS, so a note saying "Missing **Embed Links**
        // here" attached to that embed reaches nobody -- the reader who needs
        // it is the only one who never sees it.
        match degraded_delivery(Some(&perms(TEXT_REQUIRED - Permissions::EMBED_LINKS))) {
            Some(NoticeDelivery::Content(note)) => {
                assert!(note.contains("Embed Links"), "got {note}");
            },
            other => panic!("a note about EMBED_LINKS must survive the embed: {other:?}"),
        }
    }

    #[test]
    fn a_degradation_that_still_renders_embeds_rides_in_the_embed() {
        match degraded_delivery(Some(&perms(TEXT_REQUIRED - Permissions::SEND_MESSAGES))) {
            Some(NoticeDelivery::Field(note)) => {
                assert!(note.contains("Send Messages"), "got {note}");
            },
            other => panic!("embeds render here, so the note belongs in one: {other:?}"),
        }
    }

    #[test]
    fn whole_perms_are_delivered_nowhere() {
        assert!(degraded_delivery(Some(&perms(TEXT_REQUIRED))).is_none());
        assert!(degraded_delivery(None).is_none());
    }
}

/// 🪤 The tests above all exercise the private helpers in isolation. Delete
/// the notice from `build_play_reply` and the `text_perms` resolve at the call
/// site, and every one of them still passes while the feature does nothing at
/// all -- which is the same defect as a guard test that asserts a hard-coded
/// count. These pin the **wiring**: what the built reply actually carries.
#[cfg(test)]
mod degraded_notice_wiring_tests {
    use super::*;
    use crate::messaging::discord::ToPoiseReply;
    use crate::music::perms::{TextKind, TextPerms, TEXT_REQUIRED};
    use poise::serenity_prelude::all::{GenericChannelId, Permissions};

    fn perms(granted: Permissions) -> TextPerms {
        TextPerms {
            channel: GenericChannelId::new(1),
            granted,
            kind: TextKind::Channel,
        }
    }

    /// Build the reply the play path would send. An empty queue takes the
    /// `Ordering::Less` branch, which needs no track and therefore no
    /// Discord, no songbird and no network.
    async fn reply(text: Option<&TextPerms>) -> (String, Option<String>) {
        let out = build_play_reply(
            &QueueView::default(),
            async || None,
            None,
            NewQueryType(QueryType::Keywords("anything".to_string())),
            text,
        )
        .await;
        // `CreateEmbed` is a third-party builder with no accessors, so its
        // own `Serialize` is the only way to read one back. An opaque
        // payload whose shape we do not own is exactly what `Value` is for.
        let rendered = serde_json::to_value(
            crate::messaging::discord::first_embed(&out).expect("the play reply is an embed"),
        )
        .expect("CreateEmbed serialises")
        .to_string();
        (rendered, out.content)
    }

    /// The spec's missing-`EMBED_LINKS` case, as Discord receives it: a
    /// prefix `r!play` edits its placeholder into the reply (poise's
    /// `to_prefix_edit`), and in a channel without `EMBED_LINKS` that edit's
    /// content is the only part anyone sees. The note is there; the embed
    /// is kept for whoever can see it.
    #[tokio::test]
    async fn without_embed_links_the_notice_is_in_the_content_and_the_embed_is_kept() {
        let out = build_play_reply(
            &QueueView::default(),
            async || None,
            None,
            NewQueryType(QueryType::Keywords("anything".to_string())),
            Some(&perms(TEXT_REQUIRED - Permissions::EMBED_LINKS)),
        )
        .await;
        let edit = out
            .to_reply_edit()
            .0
            .to_prefix_edit(serenity::EditMessage::new());
        let v = serde_json::to_value(edit).expect("EditMessage serialises");
        assert_eq!(
            v["content"],
            "⚠️ Missing **Embed Links** here — I won't post now-playing. `/diagnose` for detail."
        );
        let embeds = v["embeds"].as_array().expect("the edit carries embeds");
        assert_eq!(embeds.len(), 1, "{v}");
        assert_eq!(embeds[0]["description"], "No tracks in queue!");
    }

    #[tokio::test]
    async fn a_degraded_text_channel_actually_reaches_the_built_embed() {
        let (embed, content) =
            reply(Some(&perms(TEXT_REQUIRED - Permissions::SEND_MESSAGES))).await;
        assert!(
            embed.contains("Limited permissions"),
            "the notice never reached the embed: {embed}"
        );
        assert!(embed.contains("Send Messages"), "got {embed}");
        assert!(
            content.is_none(),
            "embeds render here, so nothing needs to escape one: {content:?}"
        );
    }

    #[tokio::test]
    async fn whole_text_perms_leave_the_built_reply_unmarked() {
        let (embed, content) = reply(Some(&perms(TEXT_REQUIRED))).await;
        assert!(
            !embed.contains("Limited permissions"),
            "nothing is wrong, so the embed must say nothing: {embed}"
        );
        assert!(content.is_none(), "got {content:?}");
    }

    #[tokio::test]
    async fn absent_perms_leave_the_built_reply_unmarked() {
        // `resolve` returned None (cache miss). Fail open: say nothing.
        let (embed, content) = reply(None).await;
        assert!(!embed.contains("Limited permissions"), "got {embed}");
        assert!(content.is_none(), "got {content:?}");
    }

    #[tokio::test]
    async fn a_missing_embed_links_leaves_the_embed_and_rides_in_the_content() {
        // 🪤 The whole point of I3. This note must NOT be in the embed --
        // Discord strips the embed in exactly this channel -- and it must be
        // somewhere the caller can still deliver it.
        let (embed, content) = reply(Some(&perms(TEXT_REQUIRED - Permissions::EMBED_LINKS))).await;
        assert!(
            !embed.contains("Limited permissions"),
            "an embed that will be stripped must not be the only carrier: {embed}"
        );
        let content = content.expect("the note must survive outside the embed");
        assert!(content.contains("Embed Links"), "got {content}");
        assert!(
            content.contains("/diagnose"),
            "the notice must point at the diagnostic: {content}"
        );
    }
}

#[cfg(test)]
mod time_until_play_tests {
    use super::*;
    use crack_music::music::view::Requester;
    use songbird::input::AuxMetadata;

    fn s(secs: u64) -> Option<Duration> {
        Some(Duration::from_secs(secs))
    }

    /// A ready entry of this length in seconds (`None`: nobody measured it).
    fn entry(n: u128, length: Option<u64>) -> QueueEntry {
        QueueEntry::new(
            Uuid::from_u128(n),
            Some(AuxMetadata {
                title: Some(format!("t{n}")),
                duration: length.map(Duration::from_secs),
                ..Default::default()
            }),
            Some(Requester::Auto),
        )
    }

    /// A place held for a track still resolving: a title and nothing else.
    fn pending(n: u128) -> QueueEntry {
        QueueEntry {
            pending: true,
            meta: Some(AuxMetadata {
                title: Some(format!("t{n}")),
                ..Default::default()
            }),
            ..entry(n, None)
        }
    }

    fn view(entries: Vec<QueueEntry>) -> QueueView {
        QueueView {
            channel: None,
            entries,
        }
    }

    fn at(position: u64) -> Option<Playback> {
        Some(Playback {
            position: Duration::from_secs(position),
            play_time: Duration::from_secs(position),
            playing: true,
            paused: false,
            looping: false,
        })
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// A single track posts the status when the entry it filled is the
    /// current one -- not by whether the queue was empty before.
    #[test]
    fn the_status_follows_a_fill_of_the_current_entry() {
        let q = view(vec![entry(1, Some(60)), entry(2, Some(60))]);
        // Filled the front: the status, even though the queue was not empty.
        assert!(post_status(Some(id(1)), false, &q, false));
        // Filled behind the playing track: no status.
        assert!(!post_status(Some(id(2)), false, &q, true));
        // Removed before it loaded: nothing to announce.
        assert!(!post_status(None, true, &q, true));
    }

    /// Playlists add no single entry and keep the old test: they started a
    /// song in an idle bot.
    #[test]
    fn a_playlist_still_posts_the_status_when_it_started_a_song() {
        let q = view(vec![entry(1, Some(60)), entry(2, Some(60))]);
        assert!(post_status(None, false, &q, true));
        assert!(!post_status(None, false, &q, false));
        assert!(!post_status(None, false, &view(vec![]), true));
    }

    /// The reply for a place removed while it loaded says so, in words.
    #[test]
    fn a_removed_track_is_told_so() {
        let text = render(
            &CrackedMessage::Other(PLAY_REMOVED_WHILE_LOADING.to_string()),
            &RenderCx::now(),
        );
        assert!(format!("{text:?}").contains("That track was removed before it loaded."));
    }

    /// Entries are in play order, so what is ahead of `id` is what is listed
    /// before it: what is left of the front, then each track in between.
    #[test]
    fn time_until_sums_what_is_ahead_in_play_order() {
        let queue = view(vec![
            entry(1, Some(100)),
            entry(2, Some(30)),
            entry(3, Some(10)),
        ]);
        assert_eq!(time_until(&queue, at(40), id(3)), s(60 + 30));
        // The track that sits second waits only for the front.
        assert_eq!(time_until(&queue, at(40), id(2)), s(60));
        // A driver that does not answer reads as "just started".
        assert_eq!(time_until(&queue, None, id(3)), s(130));
    }

    /// A place still resolving has no length, and is not a reason to give no
    /// estimate: it adds nothing, so the estimate is the least it can be.
    #[test]
    fn time_until_counts_pending_as_zero() {
        let queue = view(vec![entry(1, Some(100)), pending(2), entry(3, Some(10))]);
        assert_eq!(time_until(&queue, None, id(3)), s(100));
        // A pending front is the same: nothing of it is left to wait for.
        let queue = view(vec![pending(1), entry(2, Some(30)), entry(3, Some(10))]);
        assert_eq!(time_until(&queue, None, id(3)), s(30));
    }

    #[test]
    fn time_until_of_the_current_is_zero() {
        let queue = view(vec![entry(1, Some(100)), entry(2, Some(30))]);
        assert_eq!(time_until(&queue, at(40), id(1)), s(0));
        assert_eq!(time_until(&queue, None, id(9)), None, "an id not queued");
    }

    /// "Estimated time until play: ∞" (a live stream playing) and "00:00" (a
    /// length nobody knew) were both computed from an unknown length.
    #[test]
    fn an_unknown_length_ahead_means_no_estimate() {
        let ahead = |lengths: &[Option<u64>]| {
            let entries = lengths
                .iter()
                .zip(1..)
                .map(|(l, n)| entry(n, *l))
                .collect::<Vec<_>>();
            let last = id(entries.len() as u128);
            time_until(&view(entries), None, last)
        };
        assert_eq!(ahead(&[None, Some(10)]), None);
        assert_eq!(ahead(&[Some(100), None, Some(10)]), None);
        assert_eq!(ahead(&[Some(100), Some(0), Some(10)]), None);
        assert_eq!(ahead(&[Some(0), Some(10)]), None);
    }

    #[test]
    fn the_estimate_is_what_is_left_of_the_playing_track_plus_the_rest() {
        let queue = view(vec![
            entry(1, Some(100)),
            entry(2, Some(30)),
            entry(3, Some(5)),
            entry(4, Some(1)),
        ]);
        assert_eq!(time_until(&queue, at(40), id(4)), s(95));
        // A position past the reported end (it happens) is not a panic.
        assert_eq!(time_until(&queue, at(130), id(3)), s(30));
    }

    /// The card says "Now playing" for the front and "Queued" for the rest,
    /// whichever mode put the track where it is.
    #[tokio::test]
    async fn the_card_is_now_playing_only_for_the_front() {
        let queue = view(vec![entry(1, Some(100)), entry(2, Some(273))]);
        let card = |queued: (Uuid, Place)| {
            let queue = queue.clone();
            async move {
                build_play_message(
                    &queue,
                    async || at(10),
                    Some(queued),
                    NewQueryType(QueryType::Keywords("x".into())),
                )
                .await
            }
        };
        assert!(matches!(
            card((id(1), Place::Back)).await,
            CrackedMessage::NowPlayingCard(_)
        ));
        match card((id(2), Place::Back)).await {
            CrackedMessage::Queued(card) => {
                assert_eq!(card.label.title.as_deref(), Some("t2"));
                assert_eq!(card.wait, s(90));
                assert_eq!(card.author, PLAY_QUEUE);
            },
            other => panic!("not a queued card: {other:?}"),
        }
    }

    /// 🪤 `/play next` says "top", every other queued reply "queue": a linear
    /// guild saw the "top" label before this took ids, and still must.
    #[tokio::test]
    async fn the_queued_card_keeps_the_label_of_where_it_went() {
        let queue = view(vec![entry(1, Some(100)), entry(2, Some(30))]);
        let author = |at: Place| {
            let queue = queue.clone();
            async move {
                match build_play_message(
                    &queue,
                    async || None,
                    Some((id(2), at)),
                    NewQueryType(QueryType::Keywords("x".into())),
                )
                .await
                {
                    CrackedMessage::Queued(card) => card.author,
                    other => panic!("not a queued card: {other:?}"),
                }
            }
        };
        assert_eq!(author(Place::Next).await, PLAY_TOP);
        assert_eq!(author(Place::Back).await, PLAY_QUEUE);
    }

    /// A reply for a track a skip has since taken off the queue says what
    /// plays, not nothing.
    #[tokio::test]
    async fn a_track_no_longer_queued_falls_back_to_what_is_playing() {
        let queue = view(vec![entry(1, Some(100))]);
        let msg = build_play_message(
            &queue,
            async || at(10),
            Some((id(7), Place::Back)),
            NewQueryType(QueryType::Keywords("x".into())),
        )
        .await;
        assert!(matches!(msg, CrackedMessage::NowPlayingCard(_)));
    }

    /// The queued reply, end to end: the card is the new track's, with its
    /// length and the wait ahead of it; behind a live stream, the length only.
    #[tokio::test]
    async fn a_queued_reply_says_the_new_tracks_length_and_its_wait() {
        let footer = |lengths: &'static [Option<u64>]| async move {
            let entries: Vec<_> = lengths.iter().zip(1..).map(|(l, n)| entry(n, *l)).collect();
            let out = build_play_reply(
                &view(entries),
                async || None,
                Some((id(2), Place::Back)),
                NewQueryType(QueryType::Keywords("anything".into())),
                None,
            )
            .await;
            let v = serde_json::to_value(
                crate::messaging::discord::first_embed(&out).expect("the play reply is an embed"),
            )
            .unwrap();
            assert_eq!(v["author"]["name"], PLAY_QUEUE);
            assert_eq!(v["title"], "t2");
            v["footer"]["text"].as_str().map(str::to_owned)
        };
        assert_eq!(
            footer(&[Some(100), Some(273)]).await.as_deref(),
            Some("Track duration: 4:33\nEstimated time until play: 1:40")
        );
        assert_eq!(
            footer(&[None, Some(273)]).await.as_deref(),
            Some("Track duration: 4:33")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::messages::PLAY_PLAYLIST;
    use crate::messaging::render::description;

    /// Discord refuses an empty `/playnext` before it reaches us.
    #[test]
    fn playnext_requires_its_query() {
        let cmd = playnext();
        assert_eq!(cmd.parameters.len(), 1);
        assert!(cmd.parameters[0].required);
    }

    #[test]
    fn the_queuing_line_escapes_the_query() {
        assert_eq!(
            queuing_text("[x](https://evil.example) @everyone"),
            r"Queuing... \[x\](https://evil.example) \@everyone"
        );
        assert_eq!(queuing_text("plain"), "Queuing... plain");
    }

    #[test]
    fn a_playlist_line_escapes_the_title_and_keeps_the_wording() {
        assert_eq!(
            playlist_line(
                "[a](b) *x*",
                "https://youtu.be/x",
                Some(Duration::from_secs(201))
            ),
            r"[\[a\](b) \*x\*](https://youtu.be/x) • `3:21`"
        );
    }

    #[test]
    fn a_playlist_line_with_no_title_or_no_http_link_is_still_sane() {
        let ten = Some(Duration::from_secs(10));
        assert_eq!(
            playlist_line("  ", "javascript:alert(1)", ten),
            "(untitled) • `0:10`"
        );
        assert_eq!(
            playlist_line("t", "https://x.example/a(b)", ten),
            "[t](https://x.example/a%28b%29) • `0:10`"
        );
    }

    /// The length reads `m:ss` like every other music message (it read
    /// `03:21`), and an unknown one is left out, not `00:00` or "Unknown
    /// duration".
    #[test]
    fn a_playlist_line_of_unknown_length_has_no_length() {
        for unknown in [None, Some(Duration::ZERO)] {
            assert_eq!(
                playlist_line("t", "https://x.example/1", unknown),
                "[t](https://x.example/1)",
                "{unknown:?}"
            );
        }
        assert_eq!(
            playlist_line("t", "https://x.example/1", Some(Duration::from_secs(3600))),
            "[t](https://x.example/1) • `1:00:00`"
        );
    }

    #[test]
    fn a_playlist_display_is_one_line_per_track() {
        let out = playlist_display(
            [
                ("a", "https://x.example/1", 60),
                ("b", "https://x.example/2", 120),
            ]
            .into_iter()
            .map(|(a, b, c)| (a.to_owned(), b.to_owned(), Some(Duration::from_secs(c)))),
        );
        assert_eq!(
            out,
            "[a](https://x.example/1) • `1:00`\n[b](https://x.example/2) • `2:00`"
        );
    }

    /// 🪤 Seen on production v0.12.1: a playlist `/play` replied with the literal
    /// text "PlaylistQueued", `{:?}` of the message instead of its text.
    #[tokio::test]
    async fn a_queued_playlist_is_announced_in_words() {
        let (data, _ids, _rx) = crate::music::ops::test_support::queue_of(2).await;
        let own = data.queues.get(crate::music::ops::test_support::GUILD);
        let queue = own.view().await;
        let out = build_play_reply(
            &queue,
            async || own.playback().await,
            None,
            NewQueryType(QueryType::PlaylistLink(
                "https://www.youtube.com/playlist?list=x".into(),
            )),
            None,
        )
        .await;
        let text = description(&out).expect("the play reply is an embed");

        assert_eq!(text, PLAY_PLAYLIST);
        assert!(!text.contains("PlaylistQueued"), "{text}");
    }

    fn ids(n: &[u128]) -> HashSet<Uuid> {
        n.iter().map(|n| Uuid::from_u128(*n)).collect()
    }

    fn failed(outcome: PlayOutcome) -> PlayError {
        PlayError {
            outcome,
            err: CrackedError::Other("late").into(),
        }
    }

    #[test]
    fn play_settlement_keeps_whatever_was_queued() {
        assert_eq!(play_settlement(&Ok(PlayOutcome::Queued)), Settlement::Keep);
        assert_eq!(
            play_settlement(&Ok(PlayOutcome::NothingQueued)),
            Settlement::Refund
        );
        // An error after the queue grew keeps the charge: the song is there.
        assert_eq!(
            play_settlement(&Err(failed(PlayOutcome::Queued))),
            Settlement::Keep
        );
        assert_eq!(
            play_settlement(&Err(failed(PlayOutcome::NothingQueued))),
            Settlement::Refund
        );
    }

    #[test]
    fn a_removed_place_is_nothing_queued_even_if_another_track_landed() {
        let trace = PlayTrace {
            queued: None,
            removed: true,
            list: None,
        };
        // Someone else's track (a new id) landed in the same window.
        assert_eq!(
            play_outcome(&trace, &ids(&[1]), &ids(&[1, 2])),
            PlayOutcome::NothingQueued
        );
        let filled = PlayTrace {
            queued: Some((Uuid::from_u128(5), Place::Back)),
            removed: false,
            list: None,
        };
        assert_eq!(
            play_outcome(&filled, &ids(&[1]), &ids(&[1])),
            PlayOutcome::Queued
        );
        assert_eq!(
            play_outcome(&PlayTrace::default(), &ids(&[1]), &ids(&[1, 2])),
            PlayOutcome::Queued
        );
    }

    /// A list's own loading places are new ids, so the diff would keep the
    /// charge for a list where nothing was found.
    #[test]
    fn a_list_is_queued_when_at_least_one_place_was_filled() {
        let list = |queued| PlayTrace {
            list: Some(ListOutcome {
                queued,
                total: 3,
                missing: vec![],
            }),
            ..PlayTrace::default()
        };
        assert_eq!(
            play_outcome(&list(0), &ids(&[1]), &ids(&[1, 2, 3, 4])),
            PlayOutcome::NothingQueued
        );
        assert_eq!(
            play_outcome(&list(1), &ids(&[1]), &ids(&[1, 2])),
            PlayOutcome::Queued
        );
    }

    /// The reply of a list is `list_reply_line`'s text, not a card.
    #[test]
    fn a_lists_reply_says_what_was_queued_and_what_was_missing() {
        let list = ListOutcome {
            queued: 25,
            total: 27,
            missing: vec!["A".into(), "B".into()],
        };
        let out = list_reply(&list, None);
        let v = serde_json::to_value(
            crate::messaging::discord::first_embed(&out).expect("the reply is an embed"),
        )
        .unwrap();
        assert_eq!(
            v["description"],
            "Queued 25 of 27 tracks. Couldn't find: A, B"
        );
    }

    #[test]
    fn a_play_is_queued_when_a_new_track_id_appears() {
        // Added, from empty and from busy.
        assert_eq!(queued_outcome(&ids(&[]), &ids(&[1])), PlayOutcome::Queued);
        assert_eq!(
            queued_outcome(&ids(&[1]), &ids(&[1, 2])),
            PlayOutcome::Queued
        );
        // Nothing added.
        assert_eq!(
            queued_outcome(&ids(&[1, 2]), &ids(&[1, 2])),
            PlayOutcome::NothingQueued
        );
        assert_eq!(
            queued_outcome(&ids(&[]), &ids(&[])),
            PlayOutcome::NothingQueued
        );
        // One ended and one was added: the length is the same, the song is in.
        assert_eq!(queued_outcome(&ids(&[1]), &ids(&[2])), PlayOutcome::Queued);
        // One ended and nothing was added.
        assert_eq!(
            queued_outcome(&ids(&[1, 2]), &ids(&[2])),
            PlayOutcome::NothingQueued
        );
        assert_eq!(
            queued_outcome(&ids(&[1]), &ids(&[])),
            PlayOutcome::NothingQueued
        );
        // A playlist adds several.
        assert_eq!(
            queued_outcome(&ids(&[1]), &ids(&[1, 2, 3, 4])),
            PlayOutcome::Queued
        );
    }
}

#[cfg(test)]
mod pins {
    #[test]
    fn the_empty_queue_embed_is_byte_stable() {
        assert_eq!(
            serde_json::to_string(&crate::messaging::discord::embed(&super::empty_queue_card()))
                .unwrap(),
            r#"{"type":"rich","description":"No tracks in queue!","footer":{"text":"No tracks in queue!","icon_url":null}}"#
        );
    }
}

#[cfg(test)]
mod mode_tests {
    use super::{list_order, optplay_request, query_text};
    use crate::errors::CrackedError;
    use crate::messaging::messages::PLAY_UNKNOWN_MODE;
    use crate::music::query::ListOrder;
    use crack_types::Mode;

    fn some(s: &str) -> Option<String> {
        Some(s.to_owned())
    }

    /// 🪤 A song may start with a word that is a mode, or begins like one.
    #[test]
    fn a_query_is_never_read_for_a_mode() {
        for song in [
            "all star smash mouth",
            "allentown billy joel",
            "next episode dr dre",
            "searching for a heart",
        ] {
            assert_eq!(query_text(some(song)), some(song));
        }
    }

    #[test]
    fn a_blank_query_is_no_query() {
        for blank in ["", "   ", "query_or_url:"] {
            assert_eq!(query_text(some(blank)), None);
        }
        assert_eq!(query_text(None), None);
        assert_eq!(query_text(some("query_or_url: a song ")), some("a song"));
    }

    #[test]
    fn optplay_takes_its_mode_from_the_mode_option() {
        for is_prefix in [true, false] {
            for (word, mode) in [
                ("next", Mode::Next),
                ("Shuffle", Mode::Shuffle),
                ("reverse", Mode::Reverse),
                ("downloadmp3", Mode::DownloadMP3),
            ] {
                let got = optplay_request(some(word), some("a song"), is_prefix).unwrap();
                assert_eq!(got, (mode, some("a song")));
            }
            for none in [None, some(" ")] {
                let got = optplay_request(none, some("a song"), is_prefix).unwrap();
                assert_eq!(got, (Mode::End, some("a song")));
            }
        }
    }

    #[test]
    fn a_prefix_optplay_with_no_mode_keeps_its_first_word() {
        let got = optplay_request(some("allentown"), some("billy joel"), true).unwrap();
        assert_eq!(got, (Mode::End, some("allentown billy joel")));
        let got = optplay_request(some("allentown"), None, true).unwrap();
        assert_eq!(got, (Mode::End, some("allentown")));
    }

    #[test]
    fn a_slash_optplay_refuses_an_unknown_mode() {
        for word in ["jump", "shufle"] {
            let refused = optplay_request(some(word), some("a song"), false);
            assert!(
                matches!(refused, Err(CrackedError::Other(PLAY_UNKNOWN_MODE))),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn only_reverse_and_shuffle_change_a_lists_order() {
        assert_eq!(list_order(Mode::Reverse), ListOrder::Reversed);
        assert_eq!(list_order(Mode::Shuffle), ListOrder::Shuffled);
        for mode in [Mode::End, Mode::Next, Mode::All] {
            assert_eq!(list_order(mode), ListOrder::AsListed);
        }
    }
}
