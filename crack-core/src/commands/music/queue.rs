use crate::{
    commands::cmd_check_music,
    errors::CrackedError,
    messaging::{
        courier,
        panel::Tracked,
        queue_panel::{self, View},
        transport::DiscordTransport,
    },
    Context, Data, Error,
};
use serenity::all::GuildId;

/// The view a new queue message starts in: page one, in the form the server
/// chose (else the bot's default).
pub(crate) async fn initial_view(data: &Data, guild: GuildId) -> View {
    View {
        page: 0,
        form: crate::music::effective_queue_form(data, guild).await,
    }
}

/// Display the current queue.
#[poise::command(
    category = "Music",
    check = "cmd_check_music",
    slash_command,
    prefix_command,
    aliases("list", "q"),
    guild_only
)]
pub async fn queue(
    ctx: Context<'_>,
    #[flag]
    #[description = "Show the help menu for this command."]
    help: bool,
) -> Result<(), Error> {
    if help {
        return crate::commands::help::wrapper(ctx).await;
    }
    queue_internal(ctx).await
}

/// Internal queue function.
///
/// Posts the queue as the command's reply and makes that reply the server's
/// queue message (the previous one is deleted). Returns at once: the buttons
/// are answered by the global `q:` handler, and redraws come from
/// [`queue_panel::redraw`].
pub async fn queue_internal(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    ctx.data()
        .voices
        .of(guild_id)
        .channel()
        .await
        .ok_or(CrackedError::NotConnected)?;

    let data = ctx.data();
    let entries = data.queue(guild_id).entries();
    tracing::info!("tracks: {:?}", entries.len());

    let (first, view) = queue_panel::render(
        &data,
        guild_id,
        &entries,
        initial_view(&data, guild_id).await,
    )
    .await;
    // `into_message` fetches the reply back from Discord, so for a slash
    // command this is the real message and not the interaction's token.
    let message = courier::reply_rendered(ctx, first, false)
        .await?
        .into_message()
        .await?;
    let transport = DiscordTransport::of(ctx.serenity_context());
    let posted = Tracked {
        channel: message.channel_id,
        id: message.id,
    };
    queue_panel::adopt(&data, &transport, guild_id, posted, view).await;
    // The queue may have changed between the render and the adopt, when a
    // redraw had no message to edit: bring the new one up to date.
    queue_panel::redraw(&data, std::sync::Arc::new(transport), guild_id).await;
    Ok(())
}

#[cfg(test)]
mod pins {
    use super::*;
    use crate::messaging::test_support::{FakeTransport, Op};
    use crate::music::ops::test_support::GUILD;
    use crack_types::QueueForm;
    use serenity::all::{GenericChannelId, MessageId};
    use std::sync::Arc;

    fn tracked(id: u64) -> Tracked {
        Tracked {
            channel: GenericChannelId::new(5),
            id: MessageId::new(id),
        }
    }

    #[tokio::test]
    async fn a_new_queue_message_starts_in_the_servers_form() {
        let collapsed = Data(Arc::new(crate::DataInner {
            queue_form_default: QueueForm::Collapsed,
            ..crate::DataInner::default()
        }));
        assert_eq!(
            initial_view(&collapsed, GUILD).await,
            View {
                page: 0,
                form: QueueForm::Collapsed
            }
        );
        let full = Data(Arc::new(crate::DataInner::default()));
        assert_eq!(
            initial_view(&full, GUILD).await,
            View {
                page: 0,
                form: QueueForm::Full
            }
        );
    }

    #[tokio::test]
    async fn a_queue_reply_replaces_the_previous_queue_message() {
        let data = Data(Arc::new(crate::DataInner {
            queue_form_default: QueueForm::Collapsed,
            ..crate::DataInner::default()
        }));
        let fake = FakeTransport::default();
        let view = initial_view(&data, GUILD).await;
        queue_panel::adopt(&data, &fake, GUILD, tracked(100), view).await;
        assert!(fake.ops().is_empty(), "the first one replaces nothing");

        queue_panel::adopt(&data, &fake, GUILD, tracked(200), view).await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100)]);
        let slot = data.queue_panel(GUILD);
        let slot = slot.lock().await;
        assert_eq!(slot.message, Some(tracked(200)));
        assert_eq!(slot.view, view);
    }
}
