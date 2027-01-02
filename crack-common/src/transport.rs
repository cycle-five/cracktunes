//! The wire to Discord for channel messages: send, edit, delete, and what the
//! cache knows of a channel. Tests swap in `test_support::FakeTransport`.

use crate::discord::ToDiscord;
use crate::render::Rendered;
use serenity::all::{
    Cache, ComponentInteraction, CreateInteractionResponse, CreateModal, GenericChannelId, GuildId,
    Http, MessageId, ModalInteraction,
};
use serenity::async_trait;
use std::sync::Arc;

/// Whether Discord refused a request because the message is already gone
/// (JSON error 10008, Unknown Message) -- deleted by hand, say.
///
/// Shared by `/clean` and the status message, which both treat an
/// already-deleted message as settled rather than as a failure.
pub fn is_unknown_message(err: &serenity::Error) -> bool {
    matches!(
        err,
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))
            if response.error.code == serenity::http::JsonErrorCode::UnknownMessage
    )
}

/// Why a send, edit or delete did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// Discord says the message is gone (deleted by hand or by `/clean`).
    UnknownMessage,
    /// Anything else, as text for the log.
    Other(String),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownMessage => f.write_str("unknown message"),
            Self::Other(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<serenity::Error> for TransportError {
    fn from(err: serenity::Error) -> Self {
        if is_unknown_message(&err) {
            Self::UnknownMessage
        } else {
            Self::Other(err.to_string())
        }
    }
}

/// Everything the layers above need from Discord, so tests can run without it.
#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(
        &self,
        channel: GenericChannelId,
        out: Rendered,
    ) -> Result<MessageId, TransportError>;
    async fn edit(
        &self,
        channel: GenericChannelId,
        id: MessageId,
        out: Rendered,
    ) -> Result<(), TransportError>;
    async fn delete(&self, channel: GenericChannelId, id: MessageId) -> Result<(), TransportError>;
    /// Take the components off a message and leave the rest of it as it is.
    /// `edit` cannot: it replaces the whole message, embed included.
    async fn clear_components(
        &self,
        channel: GenericChannelId,
        id: MessageId,
    ) -> Result<(), TransportError>;
    /// The newest message id the gateway has reported for `channel`, if the
    /// channel is cached.
    fn last_message_id(&self, guild: GuildId, channel: GenericChannelId) -> Option<MessageId>;
}

/// The real Discord behind [`Transport`].
pub struct DiscordTransport {
    pub http: Arc<Http>,
    pub cache: Arc<Cache>,
}

impl DiscordTransport {
    /// The transport a command or event handler already has the pieces for.
    #[must_use]
    pub fn of(ctx: &serenity::all::Context) -> Self {
        Self {
            http: ctx.http.clone(),
            cache: ctx.cache.clone(),
        }
    }
}

#[async_trait]
impl Transport for DiscordTransport {
    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn send(
        &self,
        channel: GenericChannelId,
        out: Rendered,
    ) -> Result<MessageId, TransportError> {
        Ok(channel.send_message(&self.http, out.to_message()).await?.id)
    }

    async fn edit(
        &self,
        channel: GenericChannelId,
        id: MessageId,
        out: Rendered,
    ) -> Result<(), TransportError> {
        #[expect(
            clippy::disallowed_methods,
            reason = "messaging is where sends are made"
        )]
        channel.edit_message(&self.http, id, out.to_edit()).await?;
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn delete(&self, channel: GenericChannelId, id: MessageId) -> Result<(), TransportError> {
        Ok(channel.delete_message(&self.http, id).await?)
    }

    #[expect(
        clippy::disallowed_types,
        reason = "clearing a message's components takes an empty CreateComponent list"
    )]
    async fn clear_components(
        &self,
        channel: GenericChannelId,
        id: MessageId,
    ) -> Result<(), TransportError> {
        #[expect(
            clippy::disallowed_methods,
            reason = "messaging is where sends are made"
        )]
        channel
            .edit_message(
                &self.http,
                id,
                serenity::all::EditMessage::new()
                    .components(Vec::<serenity::all::CreateComponent<'_>>::new()),
            )
            .await?;
        Ok(())
    }

    /// serenity sets `last_message_id` on every message-create for guild
    /// channels and threads (`cache/event.rs`). None when the guild or channel
    /// is not cached, which `placement` treats as "moved".
    fn last_message_id(&self, guild: GuildId, channel: GenericChannelId) -> Option<MessageId> {
        let guild = self.cache.guild(guild)?;
        let (channel_id, thread_id) = channel.split();
        match guild.viewable_channels.get(&channel_id) {
            Some(guild_channel) => guild_channel.base.last_message_id,
            None => guild
                .threads
                .get(&thread_id)
                .and_then(|thread| thread.base.last_message_id),
        }
    }
}

/// One button press: acknowledge it, then answer whoever pressed it. Bound
/// to its interaction, as `ReplySink` is bound to a command. Tests swap in
/// `test_support::FakePress`.
#[async_trait]
pub trait Press: Send + Sync {
    /// A deferred update: Discord stops waiting, and the message is left as is.
    async fn acknowledge(&self) -> Result<(), TransportError>;
    async fn followup(&self, out: Rendered, ephemeral: bool) -> Result<(), TransportError>;
    /// The interaction's one response: a new message, ephemeral or not. For
    /// an answer worked out from memory, well inside Discord's three seconds.
    async fn respond(&self, out: Rendered, ephemeral: bool) -> Result<(), TransportError>;
    /// The interaction's one response: redraw the message the component is on.
    async fn update(&self, out: Rendered) -> Result<(), TransportError>;
    /// The interaction's one response: open a modal over the press.
    async fn open_modal(&self, modal: CreateModal<'static>) -> Result<(), TransportError>;
}

/// The real Discord behind [`Press`].
pub struct DiscordPress<'a> {
    pub http: &'a Http,
    pub interaction: &'a ComponentInteraction,
}

#[async_trait]
impl Press for DiscordPress<'_> {
    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn acknowledge(&self) -> Result<(), TransportError> {
        Ok(self
            .interaction
            .create_response(self.http, CreateInteractionResponse::Acknowledge)
            .await?)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn followup(&self, out: Rendered, ephemeral: bool) -> Result<(), TransportError> {
        self.interaction
            .create_followup(self.http, out.to_followup(ephemeral))
            .await?;
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn respond(&self, out: Rendered, ephemeral: bool) -> Result<(), TransportError> {
        Ok(self
            .interaction
            .create_response(
                self.http,
                CreateInteractionResponse::Message(
                    out.to_interaction_message().ephemeral(ephemeral),
                ),
            )
            .await?)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn update(&self, out: Rendered) -> Result<(), TransportError> {
        Ok(self
            .interaction
            .create_response(
                self.http,
                CreateInteractionResponse::UpdateMessage(out.to_interaction_message()),
            )
            .await?)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn open_modal(&self, modal: CreateModal<'static>) -> Result<(), TransportError> {
        Ok(self
            .interaction
            .create_response(self.http, CreateInteractionResponse::Modal(modal))
            .await?)
    }
}

/// The real Discord behind [`Press`], for a modal submission.
pub struct DiscordModalPress<'a> {
    pub http: &'a Http,
    pub interaction: &'a ModalInteraction,
}

#[async_trait]
impl Press for DiscordModalPress<'_> {
    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn acknowledge(&self) -> Result<(), TransportError> {
        Ok(self
            .interaction
            .create_response(self.http, CreateInteractionResponse::Acknowledge)
            .await?)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn followup(&self, out: Rendered, ephemeral: bool) -> Result<(), TransportError> {
        self.interaction
            .create_followup(self.http, out.to_followup(ephemeral))
            .await?;
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn respond(&self, out: Rendered, ephemeral: bool) -> Result<(), TransportError> {
        Ok(self
            .interaction
            .create_response(
                self.http,
                CreateInteractionResponse::Message(
                    out.to_interaction_message().ephemeral(ephemeral),
                ),
            )
            .await?)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "messaging is where sends are made"
    )]
    async fn update(&self, out: Rendered) -> Result<(), TransportError> {
        Ok(self
            .interaction
            .create_response(
                self.http,
                CreateInteractionResponse::UpdateMessage(out.to_interaction_message()),
            )
            .await?)
    }

    async fn open_modal(&self, _modal: CreateModal<'static>) -> Result<(), TransportError> {
        Err(TransportError::Other("a modal cannot open a modal".into()))
    }
}
