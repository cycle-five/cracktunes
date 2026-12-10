use super::mute::mute_internal;
use crate::errors::CrackedError;
use crate::Context;
use crate::Error;
use async_trait::async_trait;
use rand::RngExt;
use serenity::all::{Context as SerenityContext, GuildId, User};
use songbird::{Event, EventContext, EventHandler};
use std::{sync::Arc, time::Duration};

/// Randomly mute a user in the server.
#[poise::command(
    category = "Admin",
    slash_command,
    prefix_command,
    required_permissions = "ADMINISTRATOR",
    ephemeral
)]
pub async fn random_mute(
    ctx: Context<'_>,
    #[description = "User to randomly mute and unmute"] user: User,
    #[description = "Number of seconds to wait"] n: Option<u64>,
) -> Result<(), Error> {
    // Create a handler that exists while the user is in vc
    // If the user leaves vc, the handler waits for 30 minutes
    // and then it is deleted.

    let guild_id = ctx.guild_id().unwrap();
    let voice = ctx.data().voices.of(guild_id);
    voice
        .channel()
        .await
        .ok_or(CrackedError::WrongVoiceChannel)?;

    let handler = RandomMuteHandler {
        ctx: Arc::new(ctx.serenity_context().clone()),
        user,
        guild_id,
    };

    voice
        .add_handler(
            Event::Periodic(Duration::from_secs(n.unwrap_or(2)), None),
            handler,
        )
        .await;
    Ok(())
}

pub struct RandomMuteHandler {
    pub ctx: Arc<SerenityContext>,
    pub user: User,
    pub guild_id: GuildId,
}

#[async_trait]
impl EventHandler for RandomMuteHandler {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        // let guild_id = self.guild_id.unwrap();
        // let guild = guild_id.to_guild_cached(&self.ctx).await.unwrap();
        // let member = guild.member(&self.ctx, self.user.id).await.unwrap();
        let r = rand::rng().random_range(0..100);
        if r < 50 {
            let _msg = mute_internal(&self.ctx, self.user.clone(), self.guild_id, true)
                .await
                .unwrap();
        // } else if r < 75 {
        } else {
            let _msg = mute_internal(&self.ctx, self.user.clone(), self.guild_id, false)
                .await
                .unwrap();
        }
        None
    }
}
