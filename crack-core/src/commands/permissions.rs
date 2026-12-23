use crate::{
    commands::music::gp::GP_BLOCKED_COMMANDS, guild::operations::GuildSettingsOperations,
    music::PlaybackOwner, utils::OptionTryUnwrap, Context, CrackedError, Data, Error,
};
use crack_types::discord::generic_channel_id;
use poise::serenity_prelude as serenity;
use serenity::all::{GenericChannelId, GuildId, Member, Permissions, RoleId};
use std::borrow::Cow;

/// The rules every music control obeys, typed or pressed: the slash check and
/// the now-playing buttons both call this, so they cannot drift. `command` is
/// the qualified name used by [`GP_BLOCKED_COMMANDS`] when a game owns playback.
///
/// A bot, or a member the role check refuses, is `UnauthorizedUser`; the slash
/// check turns exactly that back into a silent `Ok(false)`, as before.
pub async fn music_access(
    data: &Data,
    guild: GuildId,
    member: Option<&Member>,
    is_bot: bool,
    channel: GenericChannelId,
    command: &str,
) -> Result<(), CrackedError> {
    if is_bot {
        return Err(CrackedError::UnauthorizedUser);
    }
    let owner = data.playback_owner(guild);
    let blocks_music_control =
        owner != PlaybackOwner::Free && GP_BLOCKED_COMMANDS.contains(&command);
    let blocks_gp_start = owner == PlaybackOwner::FinishLyrics
        && matches!(command, "aa start" | "auxanonymous start" | "gp start");
    if blocks_music_control || blocks_gp_start {
        return Err(CrackedError::GameInProgress);
    }
    let music_channel = data
        .get_guild_settings(guild)
        .await
        .and_then(|settings| settings.get_music_channel())
        .and_then(|room| generic_channel_id(&room).ok());
    if let Some(allowed) = music_channel {
        if allowed != channel {
            return Err(CrackedError::NotInMusicChannel(allowed));
        }
    }
    match is_authorized_music(member.map(Cow::Borrowed), None) {
        Ok(true) => Ok(()),
        _ => Err(CrackedError::UnauthorizedUser),
    }
}

/// Public function to check if the user is authorized to use the music commands.
pub async fn cmd_check_music(ctx: Context<'_>) -> Result<bool, Error> {
    let guild_id = ctx.guild_id().try_unwrap()?;
    let channel_id: GenericChannelId = ctx.channel_id();
    let member = ctx.author_member().await;
    match music_access(
        &ctx.data(),
        guild_id,
        member.as_deref(),
        ctx.author().bot(),
        channel_id,
        &ctx.command().qualified_name,
    )
    .await
    {
        Ok(()) => {
            // The floating status message follows the conversation: remember
            // where this guild's latest music command was run.
            crate::messaging::status::note_command_channel(&ctx.data(), guild_id, channel_id).await;
            Ok(true)
        },
        // Silent, as before: a bot, or a member the role check refuses.
        Err(CrackedError::UnauthorizedUser) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// live-Discord glue, moved unchanged from guild/permissions.rs
#[cfg_attr(test, mutants::skip)]
pub async fn command_check_music(ctx: Context<'_>) -> Result<bool, Error> {
    if ctx.author().bot() {
        return Ok(false);
    };

    // let data: &Data = ctx.data();
    // let user_row = data.userinfo_db.get(ctx.author().id.into()).await?;
    // if user_row.bot_banned() {
    //     notify_banned(ctx).await?;
    //     return Ok(false);
    // }

    let Some(guild_id) = ctx.guild_id() else {
        return Ok(true);
    };

    Ok(ctx
        .data()
        .check_music_permissions(guild_id, ctx.author().id)
        .await)
}

/// Check if the user is authorized to use the music commands.
pub fn is_authorized_music(
    member: Option<Cow<'_, Member>>,
    role: Option<RoleId>,
) -> Result<bool, Error> {
    let member = match member {
        Some(m) => m,
        None => {
            tracing::warn!("No member found");
            return Ok(true);
        },
    };
    // implementation of the is_authorized_music function
    // ...
    let perms = member.permissions.unwrap_or_default();
    let has_role = role
        .map(|x| member.roles.contains(x.as_ref()))
        .unwrap_or(true);
    let is_admin = perms.contains(Permissions::ADMINISTRATOR);

    Ok(is_admin || has_role)
    // true // placeholder return value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guild::settings::GuildSettings;
    use crate::Data;
    use crack_types::discord::ToRef;
    use poise::serenity_prelude::{ChannelId, GuildId, UserId};

    const G: GuildId = GuildId::new(1);
    const MUSIC: GenericChannelId = GenericChannelId::new(10);
    const ELSEWHERE: GenericChannelId = GenericChannelId::new(11);

    async fn with_music_channel() -> Data {
        let data = Data::default();
        let mut s = GuildSettings::new(crack_types::discord::ToRef::to_ref(&G), None, None);
        s.set_music_channel(MUSIC.to_ref());
        data.guild_settings_map.write().await.insert(G, s);
        data
    }

    #[tokio::test]
    async fn anyone_may_use_music_where_no_channel_is_set() {
        let data = Data::default();
        assert!(music_access(&data, G, None, false, ELSEWHERE, "skip")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn the_music_channel_applies() {
        let data = with_music_channel().await;
        assert!(music_access(&data, G, None, false, MUSIC, "skip")
            .await
            .is_ok());
        let got = music_access(&data, G, None, false, ELSEWHERE, "skip").await;
        assert!(
            matches!(got, Err(CrackedError::NotInMusicChannel(c)) if c == MUSIC),
            "{got:?}"
        );
    }

    #[tokio::test]
    async fn a_bot_is_refused() {
        let data = Data::default();
        let got = music_access(&data, G, None, true, MUSIC, "skip").await;
        assert!(
            matches!(got, Err(CrackedError::UnauthorizedUser)),
            "{got:?}"
        );
    }

    /// Plan 2026-10-07-now-playing-buttons, Review Focus 4: while `/gp` owns playback, the blocked commands are
    /// refused in its words, and the rest still run.
    #[tokio::test]
    async fn a_game_refuses_what_it_blocks_and_only_that() {
        use crate::commands::music::gp_prompts::{GpCategories, GpCategory, GpPrompt};
        let data = Data::default();
        data.gp_start(
            G,
            UserId::new(100),
            "alice".into(),
            ChannelId::new(10),
            GenericChannelId::new(20),
            GpCategories::new([GpCategory::Nostalgia]).expect("Nostalgia has prompts"),
            vec![GpPrompt {
                category: GpCategory::Nostalgia,
                text: "p1".into(),
            }],
            120,
            None,
            crate::commands::music::GpReveal::default(),
            true,
            1_700_000_000,
        )
        .expect("a game starts");
        for blocked in ["pause", "resume", "skip", "repeat", "shuffle"] {
            let got = music_access(&data, G, None, false, MUSIC, blocked).await;
            assert!(
                matches!(got, Err(CrackedError::GameInProgress)),
                "{blocked}: {got:?}"
            );
        }
        assert!(music_access(&data, G, None, false, MUSIC, "volume")
            .await
            .is_ok());
    }

    /// `/aa start` and its other names are refused alike while the other game runs.
    #[tokio::test]
    async fn finish_the_lyrics_refuses_a_game_start_under_any_name() {
        let data = Data::default();
        for start in ["aa start", "auxanonymous start", "gp start"] {
            let got = music_access(&data, G, None, false, MUSIC, start).await;
            assert!(got.is_ok(), "{start}: {got:?}");
        }
        data.claim_playback(G, PlaybackOwner::FinishLyrics)
            .expect("playback is free");
        for start in ["aa start", "auxanonymous start", "gp start"] {
            let got = music_access(&data, G, None, false, MUSIC, start).await;
            assert!(
                matches!(got, Err(CrackedError::GameInProgress)),
                "{start}: {got:?}"
            );
        }
    }
}
