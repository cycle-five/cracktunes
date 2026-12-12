use crate::commands::{cmd_check_music, do_join, help};
use crate::{
    connection::get_voice_channel_for_user_summon,
    errors::CrackedError,
    messaging::{courier, message::CrackedMessage},
    poise_ext::ContextExt,
    Context, Error,
};
use ::serenity::all::{Channel, ChannelId, GenericChannelId, Mentionable};
use crack_types::discord::ToRef;

/// Summon the bot to your voice channel.
#[poise::command(
    category = "Music",
    check = "cmd_check_music",
    slash_command,
    prefix_command,
    aliases("join", "come here", "comehere", "come", "here"),
    guild_only
)]
pub async fn summon(
    ctx: Context<'_>,
    #[flag]
    #[description = "Show a help menu for this command."]
    help: bool,
) -> Result<(), Error> {
    if help {
        return help::wrapper(ctx).await;
    }
    // `/summon` means "come to me", so the caller's own channel is the target.
    let channel_id = {
        let guild = ctx.guild().ok_or(CrackedError::NoGuildCached)?;
        get_voice_channel_for_user_summon(&guild, &ctx.get_user_id())?
    };
    summon_internal(ctx, channel_id).await
}

/// Summon a bot to a specific voice channel.
// 🪤 No `subcommands(..)` here. poise registers a slash command's options only
// when it has no subcommands, so the `help` subcommand this once carried meant
// Discord was never told about `channel` or `channel_id_str`: the command had
// no slot to name a channel in, and every run arrived with neither.
// `commands::test::no_slash_command_loses_its_arguments_to_subcommands` holds
// that for every command.
#[poise::command(
    category = "Music",
    slash_command,
    prefix_command,
    check = "cmd_check_music",
    guild_only
)]
pub async fn summonchannel(
    ctx: Context<'_>,
    #[description = "Channel to summon the bot to."]
    #[channel_types("Voice", "Stage")]
    channel: Option<Channel>,
    #[description = "Channel Id of the channel to summon the bot to."] channel_id_str: Option<
        String,
    >,
) -> Result<(), Error> {
    let channel_id = named_channel(channel, channel_id_str)?;
    summon_internal(ctx, channel_id).await
}

/// The channel `/summonchannel` was told to join.
///
/// 🪤 Never the caller's own voice channel. This command exists to send the
/// bot somewhere the caller is *not*; both options are optional only because
/// Discord cannot say "one of these two". With neither given it used to fall
/// back to the caller's channel, like `/summon`, and so answered "We are not
/// in the same voice channel!" to exactly the person it was written for --
/// every time, while the options were not registered at all.
fn named_channel(
    channel: Option<Channel>,
    channel_id_str: Option<String>,
) -> Result<ChannelId, Error> {
    parse_channel_id(channel, channel_id_str)?.ok_or_else(|| CrackedError::NoSummonChannel.into())
}

/// Bring the bot into `channel_id`. Where the caller is sitting is not asked
/// here: each command decides its own target before calling.
pub async fn summon_internal(ctx: Context<'_>, channel_id: ChannelId) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::GuildOnly)?;

    // 🪤 This must ask for a *connected* call, not merely a registered one.
    // songbird keeps the Call after a failed join or a forced disconnect, and
    // the old `manager.get` accepted it: the `_ => call.clone()` arm below
    // returned that dead handle, so `do_join` never ran, `ensure_can_join`
    // never ran, no join was attempted and the command returned Ok having
    // sent nothing at all.
    let voice = ctx.data().voices.of(guild_id);
    match voice.channel().await {
        // 🪤 This arm used to be unreachable, and its absence was
        // user-visible. songbird reads `current_connection()` and
        // `current_channel()` from the same field, so a *connected*
        // Call always has a channel -- which meant the arm below fired
        // for every connected case, including a `/summon` into the
        // channel the bot was already sitting in. The user got a red
        // "⚠️ I'm already connected to <#X>" naming the channel they
        // had just asked for (#506).
        Some(here) if here == channel_id => {
            // Answer rather than falling through to `Ok(())` having
            // sent nothing: a command that returns without replying is
            // "The application did not respond", which is the failure
            // #499 fixed on this exact path. `/summon` into the channel
            // we are already in is a no-op, and a no-op still owes the
            // user a sentence.
            // 🪤 `AlreadyHere`, not `Summon`. `Summon` renders as
            // "Joining <#X>!" and nothing is being joined -- the bot is
            // already sitting there. Answering a no-op with a claim
            // about an action is a smaller lie than #506's red error,
            // but it is still a lie.
            courier::reply(
                ctx,
                CrackedMessage::AlreadyHere {
                    room: channel_id.to_ref(),
                },
            )
            .await?;
        },
        // Genuinely somewhere else -- the case this error is for.
        Some(here) => {
            return Err(
                CrackedError::AlreadyConnected(GenericChannelId::new(here.get()).mention()).into(),
            )
        },
        // Not connected: join.
        None => {
            do_join(ctx, guild_id, channel_id).await?;
        },
    };
    let chan_id = voice
        .channel()
        .await
        .map(|c| GenericChannelId::new(c.get()));
    if let Some(c) = chan_id {
        tracing::info!("joined channel: {c}");
    } else {
        tracing::warn!("Not in channel after join?!?");
    }
    Ok(())
}

/// Internal method to parse the channel id.
fn parse_channel_id(
    channel: Option<Channel>,
    channel_id_str: Option<String>,
) -> Result<Option<ChannelId>, Error> {
    if let Some(channel) = channel {
        return Ok(Some(channel.id().expect_channel()));
    }

    match channel_id_str {
        Some(id) => {
            tracing::warn!("channel_id_str: {:?}", id);
            match id.parse::<u64>() {
                Ok(id) => Ok(Some(ChannelId::new(id))),
                Err(e) => Err(e.into()),
            }
        },
        None => Ok(None),
    }
}

#[cfg(test)]
mod test {
    use crate::commands::music::summon::{named_channel, parse_channel_id};
    use crate::errors::CrackedError;
    use serenity::model::id::ChannelId;

    /// `/summonchannel` with no channel is refused for the missing channel,
    /// and a named one is the target whatever room the caller is in.
    #[test]
    fn summonchannel_never_falls_back_to_the_callers_channel() {
        let err = named_channel(None, None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<CrackedError>(),
            Some(&CrackedError::NoSummonChannel)
        );
        assert_eq!(
            named_channel(None, Some("123".to_string())).unwrap(),
            ChannelId::new(123)
        );
    }

    #[test]
    fn test_parse_channel_id() {
        let channel = None;

        assert_eq!(parse_channel_id(channel, None).unwrap(), None);
        assert_eq!(
            parse_channel_id(None, Some("123".to_string())).unwrap(),
            Some(ChannelId::new(123))
        );
        assert!(parse_channel_id(None, Some("abc".to_string())).is_err());
        assert_eq!(parse_channel_id(None, None).unwrap(), None);
    }
}
