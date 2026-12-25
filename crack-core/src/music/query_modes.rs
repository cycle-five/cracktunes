//! The poise half of the query type: the `mode_*` methods that queue a query
//! for the command that asked, and `query_type_from_url`, which reads the
//! guild's settings through the command's context.

use super::{
    query::{play_all_plan, NewQueryType, PlayAll, ResolvedQuery},
    queue::{queue_keyword_list, queue_resolved_list, reserve_and_resolve, PlayTrace},
};
use crate::guild::operations::GuildSettingsOperations;
use crate::messaging::interface::create_search_response;
use crate::{
    errors::CrackedError,
    http_utils,
    http_utils::check_banned_domains,
    messaging::interface::{send_no_query_provided, send_search_failed},
    utils::yt_search_select,
    Context, Error,
};
use ::serenity::all::{Attachment, CreateAttachment, CreateMessage};
use crack_metrics::ExpandSource;
use crack_music::intake::{classify, resolve, timed_expand, Limits};
use crack_music::music::{guild_queue::Place, view::QueueView};
use crack_types::{ytdl_for_url, QueryType};
use poise::ReplyHandle;
use songbird::input::{Compose as _, YoutubeDl};
use std::path::Path;

/// The ways `/play` queues a query, each tied to the invoking command's
/// context. An extension trait rather than inherent methods, so
/// [`NewQueryType`] can move to another crate without poise following it.
pub trait QueryModes {
    fn mode_download(
        &self,
        ctx: Context<'_>,
        mp3: bool,
    ) -> impl std::future::Future<Output = Result<bool, CrackedError>>;

    fn mode_search(
        &self,
        ctx: Context<'_>,
        search_reply: &ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> impl std::future::Future<Output = Result<QueueView, CrackedError>>;

    fn mode_search_keywords(
        &self,
        ctx: Context<'_>,
        keywords: String,
        search_reply: &ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> impl std::future::Future<Output = Result<QueueView, CrackedError>>;

    fn mode_queue(
        &self,
        ctx: Context<'_>,
        at: Place,
        reply: &ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> impl std::future::Future<Output = Result<(), CrackedError>>;

    fn mode_rest(
        &self,
        ctx: Context<'_>,
        search_reply: ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> impl std::future::Future<Output = Result<bool, CrackedError>>;

    fn mode_jump(
        &self,
        _ctx: Context<'_>,
    ) -> impl std::future::Future<Output = Result<bool, CrackedError>>;
}

impl QueryModes for NewQueryType {
    async fn mode_download(&self, ctx: Context<'_>, mp3: bool) -> Result<bool, CrackedError> {
        let (status, file_name) = self.get_download_status_and_filename(mp3).await?;
        // Not through the courier: the file is the message, and `Rendered`
        // carries no attachments.
        #[expect(
            clippy::disallowed_methods,
            reason = "carries a file attachment; Rendered has none"
        )]
        ctx.channel_id()
            .send_message(
                ctx.http(),
                CreateMessage::new()
                    .content(format!("Download status {}", status))
                    .add_file(CreateAttachment::path(Path::new(&file_name))?),
            )
            .await?;

        Ok(false)
    }

    async fn mode_search(
        &self,
        ctx: Context<'_>,
        search_reply: &ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> Result<QueueView, CrackedError> {
        let NewQueryType(qt) = self;
        match qt.clone() {
            QueryType::Keywords(keywords) => {
                self.mode_search_keywords(ctx, keywords.clone(), search_reply, trace)
                    .await
            },
            QueryType::YoutubeSearch(query) => {
                self.mode_search_keywords(ctx, query.clone(), search_reply, trace)
                    .await
            },
            _ => send_search_failed(&ctx).await.map(|_| QueueView::default()),
        }
    }

    async fn mode_search_keywords(
        &self,
        ctx: Context<'_>,
        keywords: String,
        search_reply: &ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> Result<QueueView, CrackedError> {
        //let reqwest_client = ctx.data().http_client.clone();
        let search_results = YoutubeDl::new_search(http_utils::get_client_old().clone(), keywords)
            .search(None)
            .await?
            .collect::<Vec<_>>();

        // let user_id = ctx.author().id;
        let qt = yt_search_select(
            ctx.serenity_context().clone(),
            ctx.channel_id(),
            search_results,
        )
        .await?;
        // The pick is the track: its place is held, and the reply says so,
        // while it resolves.
        reserve_and_resolve(ctx, &qt, Place::Back, search_reply, trace).await?;
        let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
        Ok(ctx.data().queue(guild_id).view().await)
    }

    /// Queue the query at `at`: the back for `/play`, right after the current
    /// track for `/playnext`. 🔑 The place is the only difference between the
    /// two. They used to be two functions, and drifted: a play-next song
    /// skipped the first resolver and the Lavalink rescue, and a play-next
    /// playlist kept a reader that had stopped working.
    async fn mode_queue(
        &self,
        ctx: Context<'_>,
        at: Place,
        reply: &ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> Result<(), CrackedError> {
        let NewQueryType(qt) = self;
        match qt {
            QueryType::Keywords(_)
            | QueryType::VideoLink(_)
            | QueryType::NewYoutubeDl(_)
            | QueryType::File(_) => reserve_and_resolve(ctx, qt, at, reply, trace).await?,
            QueryType::PlaylistLink(url) => {
                // The playlist page already gives title / duration / url for
                // every entry, so the tracks go straight into the queue and
                // none is looked up again.
                let tracks = timed_expand(
                    ExpandSource::YoutubePlaylist,
                    ctx.data()
                        .ct_client
                        .resolve_playlist_limit(url, ctx.data().bot_settings.get_playlist_limit()),
                )
                .await?;
                queue_resolved_list(ctx, tracks, url, at, reply, trace).await?;
            },
            QueryType::KeywordList(keywords) => {
                let queries = keywords
                    .iter()
                    .map(|x| QueryType::Keywords(x.clone()))
                    .collect();
                queue_keyword_list(ctx, queries, at, reply, trace).await?;
            },
            QueryType::YoutubeSearch(query) => {
                let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
                let res =
                    YoutubeDl::new_search(http_utils::get_client_old().clone(), query.clone())
                        .search(None)
                        .await?
                        .collect();
                let user_id = ctx.author().id;
                create_search_response(&ctx, guild_id, user_id, query.clone(), res).await?;
            },
            QueryType::None => send_no_query_provided(&ctx).await?,
        }
        Ok(())
    }

    async fn mode_rest(
        &self,
        ctx: Context<'_>,
        search_reply: ReplyHandle<'_>,
        trace: &mut PlayTrace,
    ) -> Result<bool, CrackedError> {
        let NewQueryType(qt) = self;
        match play_all_plan(qt)? {
            PlayAll::Link(url) => {
                // FIXME
                let mut src = ytdl_for_url(http_utils::get_client_old().clone(), url)?;
                let metadata = src.aux_metadata().await?;
                reserve_and_resolve(
                    ctx,
                    &QueryType::NewYoutubeDl((src, metadata)),
                    Place::Back,
                    &search_reply,
                    trace,
                )
                .await?;
                Ok(true)
            },
            PlayAll::Searches(queries) => {
                queue_keyword_list(ctx, queries, Place::Back, &search_reply, trace).await?;
                Ok(true)
            },
        }
    }

    async fn mode_jump(&self, _ctx: Context<'_>) -> Result<bool, CrackedError> {
        Err(CrackedError::Other("Not implemented yet!"))
    }
}

/// Returns the QueryType for a given URL (or query string, or file attachment)
///
/// This carried an `#[allow(dead_code)]` from 2024-11-24 (`4195522`), added
/// while `commands::music` was commented out of the build for the module port.
/// The module came back two days later in `3098fd8` and the attribute did not
/// go with it; both callers -- `doplay` and `get_metadata` -- have been live
/// ever since.
pub async fn query_type_from_url(
    ctx: Context<'_>,
    url: &str,
    file: Option<Attachment>,
) -> Result<Option<ResolvedQuery>, Error> {
    tracing::info!("url: {}", url);
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;

    let request = classify(url, file);
    let resolved = resolve(
        request,
        Limits {
            playlist: ctx.data().bot_settings.get_playlist_limit(),
        },
    )
    .await?;
    let guild_settings = ctx
        .data()
        .get_guild_settings(guild_id)
        .await
        .ok_or(CrackedError::NoGuildSettings)?;
    let query = check_banned_domains(&guild_settings, Some(resolved.query))?;
    Ok(query.map(|query| ResolvedQuery {
        query,
        shortfall: resolved.shortfall,
        cap: resolved.cap,
    }))
}
