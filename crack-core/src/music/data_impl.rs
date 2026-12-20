//! `Data`'s side of the music player: each method hands the call to the
//! [`MusicData`](super::MusicData) handle, which shares the maps.

use super::lease::{PlaybackOwner, QueueGuard};
use crate::{errors::CrackedError, guild::operations::GuildSettingsOperations, Data};
use crack_music::music::play_order::PlayMode;
use crack_types::QueueForm;
use serenity::all::GuildId;

/// The mode this guild's queue plays in: its setting, else the process
/// default. A guild with no settings loaded, or a stored value that is not a
/// mode, gets the default.
pub async fn effective_play_mode(data: &Data, guild: GuildId) -> PlayMode {
    match data.get_play_mode(guild).await {
        None => data.play_mode_default,
        Some(raw) => raw.parse().unwrap_or_else(|error| {
            tracing::warn!(%guild, "stored play mode: {error}; using the default");
            data.play_mode_default
        }),
    }
}

/// The form a new queue message starts in: the guild's setting, else the
/// process default. A guild with no settings loaded, or a stored value that is
/// not a form, gets the default.
pub async fn effective_queue_form(data: &Data, guild: GuildId) -> QueueForm {
    match data.get_queue_view(guild).await {
        None => data.queue_form_default,
        Some(raw) => raw.parse().unwrap_or_else(|error| {
            tracing::warn!(%guild, "stored queue view: {error}; using the default");
            data.queue_form_default
        }),
    }
}

impl Data {
    /// Who owns playback in this guild. A guild with no claim is [`PlaybackOwner::Free`].
    #[must_use]
    pub fn playback_owner(&self, guild_id: GuildId) -> PlaybackOwner {
        self.music_data().playback_owner(guild_id)
    }

    /// Take ownership of playback in a guild; see `MusicData::claim_playback`.
    ///
    /// # Errors
    ///
    /// [`CrackedError::GameInProgress`] if a *different* owner already holds it.
    pub fn claim_playback(
        &self,
        guild_id: GuildId,
        owner: PlaybackOwner,
    ) -> Result<(), CrackedError> {
        self.music_data().claim_playback(guild_id, owner)
    }

    /// Give up ownership of playback in a guild.
    pub fn release_playback(&self, guild_id: GuildId) {
        self.music_data().release_playback(guild_id);
    }

    /// Acquire exclusive permission to mutate this guild's queue; see
    /// `MusicData::lock_queue`.
    ///
    /// # Errors
    ///
    /// [`CrackedError::GameInProgress`] when a game owns playback and `as_` is
    /// not that owner.
    ///
    /// 🔑 Every lease taken through here sets the queue's play mode first, to
    /// [`effective_play_mode`] (the queue itself plays linear while a game
    /// owns playback). That is how a
    /// changed setting, or the process default, reaches a queue. A lease taken
    /// on [`MusicData`](crate::music::MusicData) directly (`ops::fill`, which
    /// follows a `/play` reserve made here) does not, and keeps the mode the
    /// reserve set.
    pub async fn lock_queue(
        &self,
        guild_id: GuildId,
        as_: PlaybackOwner,
        actor: crate::music::audit::Actor,
    ) -> Result<QueueGuard, CrackedError> {
        let guard = self.music_data().lock_queue(guild_id, as_, actor).await?;
        // The queue plays linear on its own while a game owns playback; the
        // guild's mode is stored for when it ends.
        let mode = effective_play_mode(self, guild_id).await;
        crate::music::ops::set_mode(&guard, mode);
        Ok(guard)
    }

    /// Get the current autoplay settings.
    pub async fn get_autoplay(&self, guild_id: GuildId) -> bool {
        self.music_data().get_autoplay(guild_id).await
    }

    /// Turn autoplay on or off for this guild, for this session.
    pub async fn set_autoplay(&self, guild_id: GuildId, autoplay: bool) {
        self.music_data().set_autoplay(guild_id, autoplay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{music::audit::Actor, DataInner};
    use crack_types::discord::ToRef;
    use serenity::all::UserId;
    use std::sync::Arc;

    const GUILD: GuildId = GuildId::new(41);

    fn data_defaulting_to(mode: PlayMode) -> Data {
        Data(Arc::new(DataInner {
            play_mode_default: mode,
            ..DataInner::default()
        }))
    }

    async fn choose(data: &Data, mode: &str) {
        data.set_play_mode(GUILD, Some(mode.to_owned()))
            .await
            .unwrap();
    }

    fn actor() -> Actor {
        Actor::web(UserId::new(9), "test")
    }

    fn data_defaulting_to_form(form: QueueForm) -> Data {
        Data(Arc::new(DataInner {
            queue_form_default: form,
            ..DataInner::default()
        }))
    }

    #[tokio::test]
    async fn a_guild_without_a_queue_view_uses_the_default() {
        let data = data_defaulting_to_form(QueueForm::Collapsed);
        assert_eq!(
            effective_queue_form(&data, GUILD).await,
            QueueForm::Collapsed,
            "no settings at all"
        );

        data.insert_guild(GUILD, crate::GuildSettings::new(GUILD.to_ref(), None, None))
            .await;
        assert_eq!(
            effective_queue_form(&data, GUILD).await,
            QueueForm::Collapsed,
            "settings, no queue view"
        );
        assert_eq!(
            effective_queue_form(&data_defaulting_to_form(QueueForm::Full), GUILD).await,
            QueueForm::Full
        );
    }

    #[tokio::test]
    async fn a_guild_queue_view_overrides_the_default() {
        let data = data_defaulting_to_form(QueueForm::Collapsed);
        data.set_queue_view(GUILD, Some("full".to_owned()))
            .await
            .unwrap();
        assert_eq!(effective_queue_form(&data, GUILD).await, QueueForm::Full);

        let data = data_defaulting_to_form(QueueForm::Full);
        data.set_queue_view(GUILD, Some("collapsed".to_owned()))
            .await
            .unwrap();
        assert_eq!(
            effective_queue_form(&data, GUILD).await,
            QueueForm::Collapsed
        );
    }

    #[tokio::test]
    async fn a_stored_value_that_is_not_a_form_uses_the_default() {
        let data = data_defaulting_to_form(QueueForm::Collapsed);
        data.set_queue_view(GUILD, Some("tiny".to_owned()))
            .await
            .unwrap();
        assert_eq!(
            effective_queue_form(&data, GUILD).await,
            QueueForm::Collapsed
        );
    }

    #[tokio::test]
    async fn a_guild_without_a_mode_uses_the_default() {
        let data = data_defaulting_to(PlayMode::RoundRobin);
        assert_eq!(
            effective_play_mode(&data, GUILD).await,
            PlayMode::RoundRobin,
            "no settings at all"
        );

        data.insert_guild(GUILD, crate::GuildSettings::new(GUILD.to_ref(), None, None))
            .await;
        assert_eq!(
            effective_play_mode(&data, GUILD).await,
            PlayMode::RoundRobin,
            "settings, no mode"
        );
        assert_eq!(
            effective_play_mode(&data_defaulting_to(PlayMode::Linear), GUILD).await,
            PlayMode::Linear
        );
    }

    #[tokio::test]
    async fn a_guild_mode_overrides_the_default() {
        let data = data_defaulting_to(PlayMode::RoundRobin);
        choose(&data, "linear").await;
        assert_eq!(effective_play_mode(&data, GUILD).await, PlayMode::Linear);

        let data = data_defaulting_to(PlayMode::Linear);
        choose(&data, "round_robin").await;
        assert_eq!(
            effective_play_mode(&data, GUILD).await,
            PlayMode::RoundRobin
        );
    }

    #[tokio::test]
    async fn a_stored_value_that_is_not_a_mode_uses_the_default() {
        let data = data_defaulting_to(PlayMode::RoundRobin);
        choose(&data, "shuffle").await;
        assert_eq!(
            effective_play_mode(&data, GUILD).await,
            PlayMode::RoundRobin
        );
    }

    #[tokio::test]
    async fn taking_the_lease_applies_the_guilds_mode() {
        let data = data_defaulting_to(PlayMode::Linear);
        assert_eq!(data.queue(GUILD).mode(), PlayMode::Linear);

        choose(&data, "round_robin").await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        assert_eq!(guard.queue().mode(), PlayMode::RoundRobin);
        drop(guard);

        data.set_play_mode(GUILD, None).await.unwrap();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        assert_eq!(
            guard.queue().mode(),
            PlayMode::Linear,
            "back to the default"
        );
    }

    #[tokio::test]
    async fn a_game_lease_forces_linear() {
        let data = data_defaulting_to(PlayMode::RoundRobin);
        choose(&data, "round_robin").await;
        data.claim_playback(GUILD, PlaybackOwner::Game).unwrap();

        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Game, actor())
            .await
            .unwrap();
        assert_eq!(guard.queue().mode(), PlayMode::Linear);
        drop(guard);

        // The game's end hands the queue back to the guild's own mode.
        data.release_playback(GUILD);
        assert_eq!(data.queue(GUILD).mode(), PlayMode::RoundRobin, "at once");
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        assert_eq!(guard.queue().mode(), PlayMode::RoundRobin);
    }
}
