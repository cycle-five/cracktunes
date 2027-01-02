use crate::connection::get_voice_channel_for_user;
use crate::guild::operations::GuildSettingsOperations;
use crate::handlers::{IdleHandler, TrackEndHandler};
use crate::messaging::courier;
use crate::messaging::message::CrackedMessage;
use crate::messaging::render::Rendered;
use crate::CrackedError;
use crate::{Context, Data, Error};
use crack_types::discord::ToRef;
// use crack_testing::ReplyHandleWrapper;
use crack_music::music::{guild_queue::GuildQueue, playing::QueueListener, voice::Voice};
use poise::serenity_prelude::Context as SerenityContext;
use serenity::all::{ChannelId, GenericChannelId, GuildId};
use songbird::{Event, EventHandler};
use std::{
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

/// Set the global handlers for the bot in a call.
pub async fn set_global_handlers(
    ctx: Context<'_>,
    guild_id: GuildId,
    channel_id: GenericChannelId,
) {
    set_global_handlers_with(ctx.serenity_context(), ctx.data(), guild_id, channel_id).await
}

/// The same, from outside a command -- a `/gp` game being resumed after a
/// restart joins voice from the guild-create handler, where there is no poise
/// context to hand over.
pub async fn set_global_handlers_with(
    serenity_ctx: &SerenityContext,
    data: Arc<Data>,
    guild_id: GuildId,
    channel_id: GenericChannelId,
) {
    // Read first: the settings are a database read, and nothing may wait on
    // the call's lock while it runs.
    let guild_settings = data
        .get_or_create_guild_settings(guild_id, None, None)
        .await;

    let timeout = guild_settings.timeout;
    let mut handlers: Vec<(Event, Box<dyn EventHandler>)> = Vec::new();
    if timeout > 0 {
        let premium = guild_settings.premium;
        handlers.push((
            Event::Periodic(Duration::from_secs(60), None),
            Box::new(IdleHandler {
                serenity_ctx: Arc::new(serenity_ctx.clone()),
                guild_id,
                channel_id,
                limit: timeout as usize,
                count: Default::default(),
                no_timeout: Arc::new(AtomicBool::new(premium)),
            }),
        ));
    }

    let queue = data.queue(guild_id);
    let listener = Arc::new(TrackEndHandler {
        guild_id,
        cache: serenity_ctx.cache.clone(),
        http: serenity_ctx.http.clone(),
        data: data.clone(),
    });
    swap_handlers(&data.voices.of(guild_id), handlers, &queue, listener).await;
}

/// Make `handlers` the call's only voice-wide handlers (one use of the call's
/// lock), and `listener` the queue's only listener.
async fn swap_handlers(
    voice: &Voice,
    handlers: Vec<(Event, Box<dyn EventHandler>)>,
    queue: &GuildQueue,
    listener: Arc<dyn QueueListener>,
) {
    if !voice.replace_handlers(handlers).await {
        tracing::warn!("no voice call to set handlers on in {:?}", voice.guild());
    }
    queue.clear_listeners();
    queue.add_listener(listener);
}

/// Get the voice connection, joining the author's channel if the bot is not
/// connected.
#[tracing::instrument(skip(ctx))]
pub async fn voice_or_join_author(ctx: Context<'_>) -> Result<Voice, CrackedError> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // Return the connection if it already exists AND actually carries one.
    // Otherwise, try to join the channel of the user who sent the message.
    //
    // 🪤 `Songbird::get` alone was the bug: a connectionless Call short-
    // circuited the join here, so `/play` and `/downvote` bypassed
    // `ensure_can_join` and enqueued into a driver connected to nothing --
    // a "Queued" embed and silence, with no error anywhere.
    let voice = ctx.data().voices.of(guild_id);
    if voice.channel().await.is_some() {
        Ok(voice)
    } else {
        let channel_id = {
            let guild = ctx.guild().ok_or(CrackedError::NoGuildCached)?;
            get_voice_channel_for_user(&guild.clone(), &ctx.author().id)?
        };

        do_join(ctx, guild_id, channel_id)
            .await
            .map_err(|err| err.into())
    }
}

pub(crate) use crack_music::music::voice::join_permitted;

/// How long a command that may wait for a held shelf runs before it tells
/// Discord the answer is on its way. Discord drops an interaction left
/// unanswered for three seconds.
const DEFER_AFTER: Duration = Duration::from_millis(1500);

/// Run `work`, and call `defer` once if it is still going after `after`.
///
/// A fast answer is sent as it always was, with no "thinking" state in front
/// of it. A slow one is deferred in time: without that the reply, right or
/// wrong, arrives after Discord has given up and the person sees "The
/// application did not respond".
///
/// `work` goes on while `defer` is sent, so nothing it holds is held for
/// longer because of it.
pub(crate) async fn defer_if_slow<T, D, DFut>(
    work: impl std::future::Future<Output = T>,
    after: Duration,
    defer: D,
) -> T
where
    D: FnOnce() -> DFut,
    DFut: std::future::Future<Output = ()>,
{
    tokio::pin!(work);
    tokio::select! {
        biased;
        out = &mut work => return out,
        () = tokio::time::sleep(after) => {},
    }
    tokio::join!(work, defer()).0
}

/// [`defer_if_slow`] for a command whose reply is for the channel.
pub(crate) async fn deferred_if_slow<T>(
    ctx: Context<'_>,
    work: impl std::future::Future<Output = T>,
) -> T {
    defer_if_slow(work, DEFER_AFTER, || async {
        if let Err(e) = ctx.defer().await {
            tracing::warn!("deferring a slow {}: {e}", ctx.command().qualified_name);
        }
    })
    .await
}

/// Tell the user we joined; if the embed cannot be delivered, retry as text.
///
/// The join has already succeeded by the time this runs, so a failure here must
/// not be reported as a failed join -- but it must not be silent either, which
/// is what the `tracing::warn!`-and-return-`Ok` it replaces did (#501). The bot
/// ended up sitting in a voice channel with nothing in the text channel saying
/// so.
///
/// 🪤 **This does NOT rescue a stranded "Bot is thinking..." placeholder, and
/// an earlier version of this comment claimed it did.** Two reasons, and they
/// do not overlap:
///
/// - For a **slash** command the reply goes out over the interaction webhook,
///   which is not gated by the text channel's `EMBED_LINKS` / `SEND_MESSAGES`.
///   So the permission case the retry exists for does not arise there.
/// - For a **prefix** command those permissions do apply -- but poise's
///   `defer()` is `if let Self::Application(ctx)`, a no-op for prefix, so there
///   is no deferred interaction to strand in the first place.
///
/// The placeholder is never cleared either way, because poise's
/// `send_application_reply` has only `create_response` and `create_followup`
/// branches and never PATCHes `@original`. That is #504, and it is untouched
/// here.
///
/// What the retry genuinely buys: a **prefix** `/summon` in a channel where
/// `EMBED_LINKS` is denied but `SEND_MESSAGES` is not now gets an answer
/// instead of silence. Cheap, and worth keeping -- just not for the reason
/// first written down.
async fn announce_join(ctx: Context<'_>, channel_id: ChannelId) {
    let Err(embed_err) = courier::reply(
        ctx,
        CrackedMessage::Summon {
            room: channel_id.to_ref(),
        },
    )
    .await
    else {
        return;
    };
    tracing::warn!("Could not answer the join with an embed: {embed_err:?}, retrying as text");
    // Content, not an embed: it is what survives a denied `EMBED_LINKS`.
    let plain = Rendered::text(
        CrackedMessage::Summon {
            room: channel_id.to_ref(),
        }
        .to_string(),
    );
    if let Err(text_err) = courier::reply_rendered(ctx, plain, false).await {
        tracing::warn!(
            "Could not answer the join at all: {text_err:?}. \
             The bot IS in {channel_id:?} but nothing in the channel says so."
        );
    }
}

/// Join a voice channel.
///
/// Defers before the handshake, and only there. Every join can
/// outlive Discord's three-second interaction deadline --
/// songbird's `gateway_timeout` is 10s -- and this is the one point every
/// command's join funnels through, so the defer belongs here rather than in
/// each of them. poise's defer is idempotent and a no-op on prefix commands,
/// so a caller that already deferred pays nothing. `/play` does defer first
/// when `ephemeral_replies` is on, and does it *privately*: Discord fixes a
/// response's visibility when it is created, so this public defer must find
/// the response already there (#535).
///
/// It sits deliberately *after* the permission gate: a refusal is cache-only
/// and answers in microseconds, so it should not spend a round-trip putting
/// the user on "thinking...".
///
/// The gate can no longer be skipped or reordered by accident -- [`JoinPermit`]
/// is the only way to reach [`join_permitted`] -- so the defer is free to sit
/// between them.
#[tracing::instrument]
pub async fn do_join(
    ctx: Context<'_>,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Result<Voice, Error> {
    // One cache read, no clone. This used to deep-copy the whole Guild --
    // every member, role, channel and presence -- for a name and one lookup.
    // The ref is confined to this block because it cannot be held across the
    // await below.
    let (guild_name, channel_name) = {
        let guild = guild_id
            .to_guild_cached(ctx.cache())
            .ok_or(CrackedError::NoGuildCached)?;
        let channel = guild.viewable_channels.get(&channel_id);
        // A channel missing from the cache is ambiguous: either Discord
        // withheld it (the bot lacks VIEW_CHANNEL, and it omits those from
        // GUILD_CREATE) or it is not a channel in this guild at all --
        // `/summonchannel` takes a raw id, so a typo lands here. Voice states
        // are NOT filtered by VIEW_CHANNEL, so a member sitting in it proves
        // it is real and merely hidden. With nobody in it we cannot tell, and
        // `NoChannelId` is the answer that does not invent a permission
        // problem on a channel that may not exist.
        if channel.is_none()
            && !guild
                .voice_states
                .iter()
                .any(|vs| vs.channel_id == Some(channel_id))
        {
            return Err(Box::new(CrackedError::NoChannelId));
        }
        (
            guild.name.to_string(),
            channel.map(|c| c.base.name.to_string()),
        )
    };
    // Logged before the gate so a refusal is visible server-side too. The
    // name is an Option because the channel we most need to report on is
    // exactly the one Discord did not send us.
    tracing::warn!(
        "Joining {} ({channel_id:?}) in {guild_name} ({guild_id:?})",
        channel_name.as_deref().unwrap_or("<not visible to us>")
    );
    // Refuse a join Discord would silently drop. Without this the voice state
    // update is accepted, nothing happens, and songbird reports TimedOut ~10s
    // later naming no permission at all.
    let permit = crate::music::perms::ensure_can_join(ctx.cache(), guild_id, channel_id)
        .map_err(|e| -> Error { Box::new(e) })?;
    // See this function's doc comment for why the defer sits exactly here.
    ctx.defer().await?;
    let voice = join_permitted(&ctx.data().music_data(), permit)
        .await
        .map_err(|err| -> Error { Box::new(CrackedError::JoinChannelError(err)) })?;
    set_global_handlers(ctx, guild_id, channel_id.widen()).await;
    announce_join(ctx, channel_id).await;
    Ok(voice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crack_music::music::{view::TrackEnded, voice::Voices};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counts(Arc<AtomicUsize>);

    #[serenity::async_trait]
    impl QueueListener for Counts {
        async fn tracks_ended(&self, ended: &[TrackEnded]) {
            self.0.fetch_add(ended.len(), Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn handlers_are_replaced_without_reading_settings_under_the_lock() {
        use crate::music::ops::test_support::{fake_player, queue_on, GUILD};
        let data = Data(Arc::new(crate::DataInner::default()));
        let music = data.music_data();
        let ids = queue_on(&music, 1).await;
        let queue = data.queue(GUILD);
        let voice = Voices::offline().of(GUILD);
        let heard = Arc::new(AtomicUsize::new(0));

        let swapping = tokio::spawn({
            let (voice, queue, heard) = (voice.clone(), queue.clone(), heard.clone());
            async move {
                for _ in 0..2 {
                    swap_handlers(&voice, Vec::new(), &queue, Arc::new(Counts(heard.clone())))
                        .await;
                }
            }
        });
        // A read of the voice completes while the swap runs.
        tokio::time::timeout(Duration::from_millis(200), voice.channel())
            .await
            .expect("a read must not wait for the handler swap");
        swapping.await.unwrap();

        // Exactly one listener after two swaps: one track end is heard once.
        fake_player(&music).finish(ids[0], Duration::from_secs(1));
        queue.settled().await;
        assert_eq!(heard.load(Ordering::SeqCst), 1);
    }
}
