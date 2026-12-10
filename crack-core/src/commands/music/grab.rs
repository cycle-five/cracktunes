use crate::commands::help;
use crate::errors::CrackedError;
use crate::messaging::courier;
use crate::messaging::interface;
use crate::messaging::messages::GRAB_DM_FAILED;
use crate::messaging::render::{render, RenderCx};
use crate::messaging::status::DiscordTransport;
use crate::poise_ext::ContextExt;
use crate::{Context, CrackedMessage, Error};

/// Send the current tack to your DMs.
#[poise::command(
    category = "Music",
    slash_command,
    prefix_command,
    aliases("save"),
    guild_only
)]
pub async fn grab(
    ctx: Context<'_>,
    #[flag]
    #[description = "Show the help menu."]
    help: bool,
) -> Result<(), Error> {
    if help {
        return help::wrapper(ctx).await;
    }
    grab_internal(ctx).await
}

/// Internal function for grab.
async fn grab_internal(ctx: Context<'_>) -> Result<(), Error> {
    let chan_id = ctx.author().create_dm_channel(&ctx).await?.id.widen();
    ctx.voice()?
        .channel()
        .await
        .ok_or(CrackedError::NotConnected)?;
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;

    let (track, playback) = ctx
        .data()
        .queue(guild_id)
        .current_and_playback()
        .await
        .ok_or(CrackedError::NothingPlaying)?;
    let msg =
        CrackedMessage::NowPlayingCard(Box::new(interface::now_playing_card(&track, playback)));
    let transport = DiscordTransport {
        http: ctx.serenity_context().http.clone(),
        cache: ctx.serenity_context().cache.clone(),
    };
    courier::post_message(&transport, chan_id, &render(&msg, &RenderCx::now()))
        .await
        .map_err(|err| {
            tracing::warn!("/grab: the DM was not delivered: {err:?}");
            CrackedError::Other(GRAB_DM_FAILED)
        })?;

    courier::reply(ctx, CrackedMessage::GrabbedNotice).await?;

    Ok(())
}
