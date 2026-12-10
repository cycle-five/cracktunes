use crate::commands::{uptime_internal, CrackedError};
use crate::messaging::message::CrackedMessage;
use crate::poise_ext::{ContextExt, PoiseContextExt};
use crate::{Context, Error};
use chrono::Duration;
use crack_music::music::view::Playback;
use crack_music::music::voice::VoiceState;
use poise::serenity_prelude as serenity;
use serenity::GenericChannelId;
use serenity::Mentionable;
use std::borrow::Cow;
use std::fmt;

/// The status of the bot.
#[derive(Debug, Clone, Default)]
pub struct BotStatus<'ctx> {
    pub name: Cow<'ctx, str>,
    pub playback: Option<Playback>,
    pub queue_len: usize,
    pub current_channel: Option<GenericChannelId>,
    pub uptime: Duration,
    pub calling_user: String,
}

/// The words the debug text has always used for a play mode. No playback
/// (nothing playing, or no answer) reads as songbird's default, `Play`.
fn play_mode_text(playback: Option<&Playback>) -> &'static str {
    match playback {
        Some(p) if p.paused => "Pause",
        Some(p) if !p.playing => "Stop",
        _ => "Play",
    }
}

impl fmt::Display for BotStatus<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            r#"
            BotStatus {{
              name: {},
              play_mode: {},
              queue_len: {},
              current_channel: {:?},
              uptime: {:?}
            }}"#,
            self.name,
            play_mode_text(self.playback.as_ref()),
            self.queue_len,
            self.current_channel,
            self.uptime
        )
    }
}

#[poise::command(
    category = "Utility",
    slash_command,
    prefix_command,
    guild_only,
    owners_only
)]
pub async fn debug(ctx: Context<'_>) -> Result<(), Error> {
    debug_internal(ctx).await
}

pub async fn debug_internal(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::GuildOnly)?;
    let _guild = ctx.guild().ok_or(CrackedError::NoGuildCached)?.clone();
    let user_id = ctx.get_user_id();
    let mention_caller = user_id.mention().to_string();
    let bot_name = ctx.cache().current_user().mention().to_string();

    // Get the voice channel we're in if any.
    //
    // `state`, not `channel`, on purpose (#507): a debug dump wants whatever
    // songbird holds, connected or not. A Call stranded by a failed join is
    // exactly what someone debugging needs to see, not have filtered out.
    let state = ctx.data().voices.of(guild_id).state().await;
    let mut vc_status = if state == VoiceState::Absent {
        Default::default()
    } else {
        let channel_id = match state {
            VoiceState::Connected(channel) | VoiceState::Unconnected(Some(channel)) => {
                Some(channel)
            },
            VoiceState::Absent | VoiceState::Unconnected(None) => None,
        };
        let (view, playback) = ctx.data().queue(guild_id).view_and_playback().await;

        if view.is_empty() {
            Default::default()
        } else {
            BotStatus {
                playback,
                current_channel: channel_id.map(|id| serenity::GenericChannelId::new(id.get())),
                queue_len: view.len(),
                ..Default::default()
            }
        }
    };
    let uptime = match uptime_internal(ctx).await {
        CrackedMessage::Uptime { seconds, .. } => Duration::seconds(seconds as i64),
        _ => Duration::zero(),
    };
    vc_status.uptime = uptime;
    vc_status.name = Cow::Owned(bot_name);
    vc_status.calling_user = mention_caller;

    let msg = vc_status.to_string();
    ctx.send_reply(CrackedMessage::Other(msg), true).await?;

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn test_print_bot_status() {
        let bot_status = BotStatus {
            name: Cow::Owned("bot".to_string()),
            playback: None,
            queue_len: 1,
            current_channel: Some(GenericChannelId::new(1)),
            uptime: Duration::seconds(1),
            calling_user: "user".to_string(),
        };

        let msg = bot_status.to_string();

        assert!(msg.contains("bot"));
    }
}
