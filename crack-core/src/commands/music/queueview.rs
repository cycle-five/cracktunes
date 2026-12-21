//! `/queueview`: which form a new queue message starts in on this server.
use crate::{
    commands::help,
    errors::CrackedError,
    guild::operations::GuildSettingsOperations,
    messaging::{courier, message::CrackedMessage},
    music::effective_queue_form,
    Context, Data, Error,
};
use crack_types::QueueForm;
use serenity::all::GuildId;

/// What `/queueview` can be told to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, poise::ChoiceParameter)]
pub enum QueueViewChoice {
    /// The queue lists its tracks, ten to a page.
    #[name = "full"]
    Full,
    /// The queue shows a short summary of whose turn comes when.
    #[name = "collapsed"]
    Collapsed,
    /// Forget this server's choice and follow the bot's default.
    #[name = "default"]
    Default,
}

impl QueueViewChoice {
    /// What is stored for the choice: `None` follows the bot's default.
    fn stored(self) -> Option<QueueForm> {
        match self {
            Self::Full => Some(QueueForm::Full),
            Self::Collapsed => Some(QueueForm::Collapsed),
            Self::Default => None,
        }
    }
}

/// Choose the form a new queue message starts in, or see the current one.
#[poise::command(
    category = "Settings",
    slash_command,
    prefix_command,
    guild_only,
    required_permissions = "ADMINISTRATOR",
    default_member_permissions = "ADMINISTRATOR"
)]
pub async fn queueview(
    ctx: Context<'_>,
    #[description = "full, collapsed, or default to follow the bot's default."] form: Option<
        QueueViewChoice,
    >,
    #[flag]
    #[description = "Show help menu."]
    flag: bool,
) -> Result<(), Error> {
    if flag {
        return help::wrapper(ctx).await;
    }
    queueview_internal(ctx, form).await
}

/// Report the form, or save a new one, then say what happened.
pub async fn queueview_internal(
    ctx: Context<'_>,
    choice: Option<QueueViewChoice>,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let msg = match choice {
        None => report(&ctx.data(), guild_id).await,
        Some(choice) => change(&ctx.data(), guild_id, choice).await?,
    };
    courier::reply(ctx, msg).await?;
    Ok(())
}

/// The form in force, and whether the server chose it.
async fn report(data: &Data, guild_id: GuildId) -> CrackedMessage {
    CrackedMessage::QueueViewIs {
        form: effective_queue_form(data, guild_id).await.to_string(),
        is_default: data.get_queue_view(guild_id).await.is_none(),
    }
}

/// Save `choice` and say so. Queue messages already on screen keep the form
/// they have; the choice is where the next one starts.
async fn change(
    data: &Data,
    guild_id: GuildId,
    choice: QueueViewChoice,
) -> Result<CrackedMessage, CrackedError> {
    data.set_queue_view(guild_id, choice.stored().map(|form| form.to_string()))
        .await?;
    Ok(CrackedMessage::QueueViewSet {
        form: effective_queue_form(data, guild_id).await.to_string(),
        is_default: choice == QueueViewChoice::Default,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DataInner;
    use poise::serenity_prelude::all::Permissions;
    use std::sync::Arc;

    const GUILD: GuildId = GuildId::new(52);

    fn data_defaulting_to(form: QueueForm) -> Data {
        Data(Arc::new(DataInner {
            queue_form_default: form,
            ..DataInner::default()
        }))
    }

    #[test]
    fn queueview_is_built_and_registered_for_admins() {
        let command = super::queueview();

        assert!(command.slash_action.is_some(), "a slash command");
        assert!(command.guild_only, "guild only");
        assert!(command
            .required_permissions
            .contains(Permissions::ADMINISTRATOR));
        assert!(command
            .default_member_permissions
            .contains(Permissions::ADMINISTRATOR));
        let form = command
            .parameters
            .iter()
            .find(|p| p.name == "form")
            .expect("a form parameter");
        assert!(!form.required, "no argument reports the form");
        let names: Vec<_> = form.choices.iter().map(|c| c.name.to_string()).collect();
        assert_eq!(names, ["full", "collapsed", "default"]);

        assert!(
            crate::commands::commands_to_register()
                .into_iter()
                .any(|command| command.name == "queueview"),
            "registered"
        );
    }

    #[tokio::test]
    async fn with_no_argument_it_reports_the_form_and_whether_it_is_the_default() {
        let data = data_defaulting_to(QueueForm::Collapsed);
        assert_eq!(
            report(&data, GUILD).await,
            CrackedMessage::QueueViewIs {
                form: "collapsed".into(),
                is_default: true
            }
        );

        change(&data, GUILD, QueueViewChoice::Full).await.unwrap();
        assert_eq!(
            report(&data, GUILD).await,
            CrackedMessage::QueueViewIs {
                form: "full".into(),
                is_default: false
            }
        );
    }

    #[tokio::test]
    async fn a_choice_is_saved() {
        let data = data_defaulting_to(QueueForm::Full);

        let said = change(&data, GUILD, QueueViewChoice::Collapsed)
            .await
            .unwrap();
        assert_eq!(
            said,
            CrackedMessage::QueueViewSet {
                form: "collapsed".into(),
                is_default: false
            }
        );
        assert_eq!(
            data.get_queue_view(GUILD).await.as_deref(),
            Some("collapsed")
        );
    }

    #[tokio::test]
    async fn default_forgets_the_choice_and_follows_the_bot() {
        let data = data_defaulting_to(QueueForm::Full);
        change(&data, GUILD, QueueViewChoice::Collapsed)
            .await
            .unwrap();

        let said = change(&data, GUILD, QueueViewChoice::Default)
            .await
            .unwrap();
        assert_eq!(
            said,
            CrackedMessage::QueueViewSet {
                form: "full".into(),
                is_default: true
            }
        );
        assert_eq!(data.get_queue_view(GUILD).await, None);
    }
}
