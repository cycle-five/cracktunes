//! `/playmode`: how this server's queue picks what plays next.
use crate::{
    commands::help,
    errors::CrackedError,
    guild::operations::GuildSettingsOperations,
    messaging::{courier, message::CrackedMessage},
    music::{audit::Actor, effective_play_mode, from_ctx::ActorFromCtx, ops},
    Context, Data, Error,
};
use crack_music::music::play_order::PlayMode;
use serenity::all::GuildId;

/// What `/playmode` can be told to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, poise::ChoiceParameter)]
pub enum PlayModeChoice {
    /// Tracks play in the order they were added.
    #[name = "linear"]
    Linear,
    /// Each person's tracks take turns.
    #[name = "round_robin"]
    RoundRobin,
    /// Forget this server's choice and follow the bot's default.
    #[name = "default"]
    Default,
}

impl PlayModeChoice {
    /// What is stored for the choice: `None` follows the bot's default.
    fn stored(self) -> Option<PlayMode> {
        match self {
            Self::Linear => Some(PlayMode::Linear),
            Self::RoundRobin => Some(PlayMode::RoundRobin),
            Self::Default => None,
        }
    }
}

/// Choose how this server's queue picks what plays next, or see the current
/// mode.
#[poise::command(
    category = "Settings",
    slash_command,
    prefix_command,
    guild_only,
    required_permissions = "ADMINISTRATOR",
    default_member_permissions = "ADMINISTRATOR"
)]
pub async fn playmode(
    ctx: Context<'_>,
    #[description = "linear, round_robin, or default to follow the bot's default."] mode: Option<
        PlayModeChoice,
    >,
    #[flag]
    #[description = "Show help menu."]
    flag: bool,
) -> Result<(), Error> {
    if flag {
        return help::wrapper(ctx).await;
    }
    playmode_internal(ctx, mode).await
}

/// Report the mode, or save a new one and apply it to the live queue, then say
/// what happened.
pub async fn playmode_internal(
    ctx: Context<'_>,
    choice: Option<PlayModeChoice>,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let msg = match choice {
        None => report(&ctx.data(), guild_id).await,
        Some(choice) => change(&ctx.data(), guild_id, Actor::from_ctx(&ctx), choice).await?,
    };
    courier::reply(ctx, msg).await?;
    Ok(())
}

/// The mode in force, and whether the server chose it.
async fn report(data: &Data, guild_id: GuildId) -> CrackedMessage {
    CrackedMessage::PlayModeIs {
        mode: effective_play_mode(data, guild_id).await.to_string(),
        is_default: data.get_play_mode(guild_id).await.is_none(),
    }
}

/// Save `choice`, put it in force on the live queue, and say so.
///
/// A game's queue stays linear while the game lasts: the lease is taken as
/// whoever holds playback, the queue remembers the choice, and plays it the
/// moment the game ends.
async fn change(
    data: &Data,
    guild_id: GuildId,
    actor: Actor,
    choice: PlayModeChoice,
) -> Result<CrackedMessage, CrackedError> {
    data.set_play_mode(guild_id, choice.stored().map(|mode| mode.to_string()))
        .await?;
    let mode = effective_play_mode(data, guild_id).await;
    match data
        .lock_queue(guild_id, data.playback_owner(guild_id), actor)
        .await
    {
        Ok(guard) => ops::set_mode(&guard, mode),
        // A game started in between: the lease it took sets the mode later.
        Err(CrackedError::GameInProgress) => {},
        Err(e) => return Err(e),
    }
    Ok(CrackedMessage::PlayModeSet {
        mode: mode.to_string(),
        is_default: choice == PlayModeChoice::Default,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DataInner;
    use crack_music::music::PlaybackOwner;
    use poise::serenity_prelude::all::Permissions;
    use std::sync::Arc;

    const GUILD: GuildId = GuildId::new(51);

    fn actor() -> Actor {
        Actor::web(serenity::all::UserId::new(9), "test")
    }

    fn data_defaulting_to(mode: PlayMode) -> Data {
        Data(Arc::new(DataInner {
            play_mode_default: mode,
            ..DataInner::default()
        }))
    }

    #[test]
    fn playmode_is_built_and_registered_for_admins() {
        let command = super::playmode();

        assert!(command.slash_action.is_some(), "a slash command");
        assert!(command.guild_only, "guild only");
        assert!(command
            .required_permissions
            .contains(Permissions::ADMINISTRATOR));
        assert!(command
            .default_member_permissions
            .contains(Permissions::ADMINISTRATOR));
        let mode = command
            .parameters
            .iter()
            .find(|p| p.name == "mode")
            .expect("a mode parameter");
        assert!(!mode.required, "no argument reports the mode");
        let names: Vec<_> = mode.choices.iter().map(|c| c.name.to_string()).collect();
        assert_eq!(names, ["linear", "round_robin", "default"]);

        assert!(
            crate::commands::commands_to_register()
                .into_iter()
                .any(|command| command.name == "playmode"),
            "registered"
        );
    }

    #[tokio::test]
    async fn with_no_argument_it_reports_the_mode_and_whether_it_is_the_default() {
        let data = data_defaulting_to(PlayMode::RoundRobin);
        assert_eq!(
            report(&data, GUILD).await,
            CrackedMessage::PlayModeIs {
                mode: "round_robin".into(),
                is_default: true
            }
        );

        change(&data, GUILD, actor(), PlayModeChoice::Linear)
            .await
            .unwrap();
        assert_eq!(
            report(&data, GUILD).await,
            CrackedMessage::PlayModeIs {
                mode: "linear".into(),
                is_default: false
            }
        );
    }

    #[tokio::test]
    async fn a_choice_is_saved_and_reaches_the_live_queue() {
        let data = data_defaulting_to(PlayMode::Linear);
        assert_eq!(data.queue(GUILD).mode(), PlayMode::Linear);

        let said = change(&data, GUILD, actor(), PlayModeChoice::RoundRobin)
            .await
            .unwrap();
        assert_eq!(
            said,
            CrackedMessage::PlayModeSet {
                mode: "round_robin".into(),
                is_default: false
            }
        );
        assert_eq!(
            data.get_play_mode(GUILD).await.as_deref(),
            Some("round_robin")
        );
        assert_eq!(data.queue(GUILD).mode(), PlayMode::RoundRobin);
    }

    #[tokio::test]
    async fn default_forgets_the_choice_and_follows_the_bot() {
        let data = data_defaulting_to(PlayMode::Linear);
        change(&data, GUILD, actor(), PlayModeChoice::RoundRobin)
            .await
            .unwrap();

        let said = change(&data, GUILD, actor(), PlayModeChoice::Default)
            .await
            .unwrap();
        assert_eq!(
            said,
            CrackedMessage::PlayModeSet {
                mode: "linear".into(),
                is_default: true
            }
        );
        assert_eq!(data.get_play_mode(GUILD).await, None);
        assert_eq!(data.queue(GUILD).mode(), PlayMode::Linear);
    }

    #[tokio::test]
    async fn during_a_game_the_choice_is_saved_but_the_queue_stays_linear() {
        let data = data_defaulting_to(PlayMode::Linear);
        data.claim_playback(GUILD, PlaybackOwner::Game).unwrap();

        change(&data, GUILD, actor(), PlayModeChoice::RoundRobin)
            .await
            .unwrap();
        assert_eq!(
            data.get_play_mode(GUILD).await.as_deref(),
            Some("round_robin")
        );
        assert_eq!(data.queue(GUILD).mode(), PlayMode::Linear);

        // The game ends: the choice is in force at once, no lease needed.
        data.release_playback(GUILD);
        assert_eq!(data.queue(GUILD).mode(), PlayMode::RoundRobin);
    }
}
