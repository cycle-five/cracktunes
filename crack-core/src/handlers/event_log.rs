use std::sync::Arc;

use super::event_log_impl::{
    log_automod_command_execution, log_automod_rule_create, log_automod_rule_update,
    log_channel_delete, log_command_permissions_update, log_guild_ban_addition,
    log_guild_ban_removal, log_guild_create, log_guild_delete_event, log_guild_member_addition,
    log_guild_member_removal, log_guild_role_create, log_guild_role_delete, log_guild_role_update,
    log_guild_scheduled_event_create, log_guild_scheduled_event_delete,
    log_guild_scheduled_event_update, log_guild_scheduled_event_user_add,
    log_guild_scheduled_event_user_remove, log_guild_stickers_update, log_integration_create,
    log_integration_delete, log_integration_update, log_interaction_create, log_invite_create,
    log_invite_delete, log_message, log_message_delete, log_message_update, log_reaction_add,
    log_reaction_remove, log_typing_start_noop, log_unimplemented_event, log_user_update,
    log_voice_channel_status_update, log_voice_state_update,
};
use crate::{
    errors::CrackedError,
    guild::cache::{forget_bot_messages, remember_bot_message, touch_bot_message},
    guild::settings::GuildSettings,
    log_event, log_event2,
    messaging::interface::send_log_embed_thumb,
    ArcTRwMap, Data, Error,
};
use cfg_if;
use colored::Colorize;
use crack_model::RoomRef;
use crack_types::discord::{generic_channel_id, ToRef};
use poise::serenity_prelude as serenity;
use poise::serenity_prelude::{FullEvent, GenericChannelId, GuildCreateGuild, GuildId};
use serde::{ser::SerializeStruct, Serialize};
use serenity::User;

/// Commands whose interactions the event log must never record.
fn kept_out_of_event_log(command: &str) -> bool {
    command == "wallet"
}

/// The top-level command name of a command or autocomplete interaction.
fn interaction_command_name(interaction: &serenity::Interaction) -> Option<&str> {
    match interaction {
        serenity::Interaction::Command(int) => Some(int.data.name.as_str()),
        serenity::Interaction::Autocomplete(int) => Some(int.data.name.as_str()),
        _ => None,
    }
}

/// serenity's `FullEvent` dropped `snake_case_name()`; the enum now derives
/// `strum::IntoStaticStr`, which yields SCREAMING_SNAKE_CASE variant names.
#[must_use]
pub fn full_event_name(event: &FullEvent) -> &'static str {
    <&'static str>::from(event)
}

#[derive(Debug)]
pub struct LogEntry<T: Serialize> {
    pub name: String,
    pub notes: String,
    pub event: T,
}

impl<T: Serialize> Serialize for LogEntry<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let n = if self.notes.is_empty() { 2 } else { 3 };
        let mut state = serializer.serialize_struct("LogEntry", n)?;
        state.serialize_field("name", &self.name)?;
        if !self.notes.is_empty() {
            state.serialize_field("notes", &self.notes)?;
        }
        state.serialize_field("event", &self.event)?;
        state.end()
    }
}

/// Get the log channel for the given event type.
pub fn log_channel_for(settings: &GuildSettings, event: &FullEvent) -> Option<RoomRef> {
    // Presence updates are never logged; answering here keeps them off the
    // "Event Not Implemented" warning below.
    if matches!(event, FullEvent::PresenceUpdate { .. }) {
        return None;
    }
    let log_settings = settings.log_settings.clone().unwrap_or_default();
    match event {
        FullEvent::GuildMemberAddition { .. } | FullEvent::GuildMemberRemoval { .. } => {
            log_settings
                .get_join_leave_log_channel()
                .or(log_settings.get_all_log_channel())
        },
        FullEvent::GuildBanRemoval { .. }
        | FullEvent::GuildBanAddition { .. }
        | FullEvent::GuildScheduledEventCreate { .. }
        | FullEvent::GuildScheduledEventUpdate { .. }
        | FullEvent::GuildScheduledEventDelete { .. }
        | FullEvent::GuildScheduledEventUserAdd { .. }
        | FullEvent::GuildScheduledEventUserRemove { .. }
        | FullEvent::GuildStickersUpdate { .. }
        | FullEvent::GuildCreate { .. }
        | FullEvent::GuildDelete { .. }
        | FullEvent::GuildEmojisUpdate { .. }
        | FullEvent::GuildIntegrationsUpdate { .. }
        | FullEvent::GuildMemberUpdate { .. }
        | FullEvent::GuildMembersChunk { .. }
        | FullEvent::GuildRoleCreate { .. }
        | FullEvent::GuildRoleDelete { .. }
        | FullEvent::GuildRoleUpdate { .. }
        | FullEvent::GuildUpdate { .. } => log_settings
            .get_server_log_channel()
            .or(log_settings.get_all_log_channel()),
        FullEvent::Message { .. }
        | FullEvent::Resume { .. }
        | FullEvent::ShardStageUpdate { .. }
        | FullEvent::WebhookUpdate { .. }
        | FullEvent::CommandPermissionsUpdate { .. }
        | FullEvent::AutoModActionExecution { .. }
        | FullEvent::AutoModRuleCreate { .. }
        | FullEvent::AutoModRuleUpdate { .. }
        | FullEvent::AutoModRuleDelete { .. }
        | FullEvent::CacheReady { .. }
        | FullEvent::ChannelCreate { .. }
        | FullEvent::CategoryCreate { .. }
        | FullEvent::CategoryDelete { .. }
        | FullEvent::ChannelDelete { .. }
        | FullEvent::ChannelPinsUpdate { .. }
        | FullEvent::ChannelUpdate { .. }
        | FullEvent::IntegrationCreate { .. }
        | FullEvent::IntegrationUpdate { .. }
        | FullEvent::IntegrationDelete { .. }
        | FullEvent::InteractionCreate { .. }
        | FullEvent::InviteCreate { .. }
        | FullEvent::InviteDelete { .. }
        | FullEvent::MessageDelete { .. }
        | FullEvent::MessageDeleteBulk { .. }
        | FullEvent::MessageUpdate { .. }
        | FullEvent::ReactionAdd { .. }
        | FullEvent::ReactionRemove { .. }
        | FullEvent::ReactionRemoveAll { .. }
        | FullEvent::Ready { .. }
        | FullEvent::StageInstanceCreate { .. }
        | FullEvent::StageInstanceDelete { .. }
        | FullEvent::StageInstanceUpdate { .. }
        | FullEvent::ThreadCreate { .. }
        | FullEvent::ThreadDelete { .. }
        | FullEvent::ThreadListSync { .. }
        | FullEvent::ThreadMemberUpdate { .. }
        | FullEvent::ThreadMembersUpdate { .. }
        | FullEvent::ThreadUpdate { .. }
        | FullEvent::TypingStart { .. }
        | FullEvent::UserUpdate { .. }
        | FullEvent::VoiceServerUpdate { .. }
        | FullEvent::VoiceStateUpdate { .. } => {
            // tracing::warn!(
            //     "{}",
            //     format!("Event: {:?}", event).as_str().to_string().white()
            // );
            log_settings.get_all_log_channel()
        },
        //| FullEvent::GuildUnavailable { .. }
        // | FullEvent::Unknown { .. }
        _ => {
            tracing::warn!("Event Not Implemented: {:?}", event);
            None
        },
    }
}

/// Gets the log channel for a given guild.
pub async fn get_log_channel(
    channel_name: &str,
    guild_id: GuildId,
    data: Arc<Data>,
) -> Option<GenericChannelId> {
    let guild_settings_map = data.guild_settings_map.read().await;
    guild_settings_map
        .get(&guild_id)
        .and_then(|x| x.get_log_channel(channel_name))
        .and_then(|room| generic_channel_id(&room).ok())
}

// .unwrap_or_else(|| {
//     tracing::error!("Failed to get guild_settings for guild_id {}", guild_id);
//     Err(CrackedError::LogChannelWarning(
//         full_event_name(event),
//         guild_id,
//     ))
// })?
// .clone();

/// Whether the guild has asked for events in this channel to go unlogged.
fn is_ignored(settings: &GuildSettings, channel_id: GenericChannelId) -> bool {
    settings.ignored_channels.contains(&channel_id.to_ref())
}

/// Gets the log channel for a given event and guild.
pub async fn get_channel_id(
    guild_settings_map: &ArcTRwMap<GuildId, GuildSettings>,
    guild_id: GuildId,
    event: &FullEvent,
) -> Result<GenericChannelId, CrackedError> {
    let guild_settings_map = guild_settings_map.read().await;

    match guild_settings_map.get(&guild_id) {
        Some(guild_settings) => match log_channel_for(guild_settings, event)
            .and_then(|room| generic_channel_id(&room).ok())
        {
            Some(channel_id) => {
                if is_ignored(guild_settings, channel_id) {
                    return Err(CrackedError::LogChannelWarning(
                        full_event_name(event),
                        guild_id,
                    ));
                }
                Ok(channel_id)
            },
            None => Err(CrackedError::LogChannelWarning(
                full_event_name(event),
                guild_id,
            )),
        },
        // A guild we hold no settings for has not opted into event logging.
        // This used to fall back to a single hardcoded channel ID living in one
        // specific server, so every event in every other guild tried to post
        // there and came back 403 Missing Access. Without a database the
        // settings map is empty, so that was every guild.
        None => Err(CrackedError::LogChannelWarning(
            full_event_name(event),
            guild_id,
        )),
    }
}

#[cfg(feature = "crack-activity")]
/// Updates the activity map with the latest presence.
pub async fn update_activity_map(data: Arc<Data>, presence: serenity::Presence) {
    let id = presence.user.id;
    let activity = presence.activities.first();
    if let Some(activity) = activity {
        data.user_activity_map.insert(id, activity.clone());
    } else {
        if let Some(old_activity) = data.user_activity_map.remove(&id) {
            data.activity_user_map
                .alter(old_activity.1.name.as_str(), |_, v| {
                    v.remove(&id);
                    v
                });
            tracing::trace!("Removed Activity {:?}", old_activity);
        }
    }
}

/// Handles (routes and logs) an event.
/// Currently doesn't handle all events.
#[tracing::instrument(skip(ctx, data_global))]
pub async fn handle_event(
    ctx: &serenity::all::Context,
    event_in: &FullEvent,
    data_global: Arc<Data>,
) -> Result<(), Error> {
    use crate::{db::GuildEntity, guild::settings::DEFAULT_PREFIX};
    let event_log = std::sync::Arc::new(&data_global.event_log_async);
    let event_name = full_event_name(event_in);
    let guild_settings = &data_global.guild_settings_map;

    match event_in {
        FullEvent::PresenceUpdate { old_data, new_data } => {
            let _ = old_data;
            let _ = new_data;
            #[cfg(feature = "crack-activity")]
            update_activity_map(data_global.clone(), new_data.clone()).await;
            cfg_if::cfg_if! {
                if #[cfg(feature = "ignore-presence-log")] {
                    Ok(())
                } else {
                    log_event!(
                        log_presence_update,
                        guild_settings,
                        event_in,
                        new_data,
                        &new_data.guild_id.unwrap(),
                        &ctx,
                        event_log,
                        event_name
                    )
                }
            }
        },
        FullEvent::GuildMemberAddition { new_member } => {
            log_event!(
                log_guild_member_addition,
                guild_settings,
                event_in,
                new_member,
                new_member.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildMemberRemoval {
            member_data_if_available,
            guild_id,
            user,
        } => {
            let log_data = (guild_id, user, member_data_if_available);
            log_event!(
                log_guild_member_removal,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::VoiceStateUpdate { old, new } => {
            let log_data = &(old, new);
            let guild_id = new.guild_id.unwrap_or(GuildId::new(1));
            log_event2!(
                log_voice_state_update,
                guild_settings,
                event_in,
                log_data,
                guild_id,
                ctx,
                event_log,
                event_name
            )
        },
        FullEvent::Message { new_message } => {
            // 🪤 A message with no guild id is **a DM**, which is the ordinary
            // case, not a failure. This used to be
            // `ok_or(CrackedError::NoGuildId)?`, and the caller in
            // `handlers/serenity.rs` logs anything that is not
            // `LogChannelWarning` at ERROR -- so every DM the bot received
            // produced `Error handling event: ⚠️ No GuildId Found!` (#511).
            //
            // That `LogChannelWarning` carve-out exists for exactly this class
            // ("a guild that has not configured a log channel is the ordinary
            // case"); a DM is its second member. Answering here rather than
            // teaching the error sink to ignore another error keeps the
            // decision where it belongs: there is no guild, so there is no
            // guild log channel, so there is nothing to do.
            let Some(guild_id) = new_message.guild_id else {
                return Ok(());
            };
            // let my_id = ctx.get_bot_id().await.unwrap_or(UserId::new(1));

            // 🔑 Every message the bot sends is remembered for `/clean` here, so
            // no send path has to: see `remember_bot_message`. This once wrote
            // to `guild_cache_map`, which `/clean` never reads, and asked
            // Discord for the bot's own user on every message.
            let bot_id = ctx.cache.current_user().id;
            if new_message.author.id == bot_id {
                remember_bot_message(
                    &data_global.id_cache_map,
                    guild_id,
                    new_message.clone(),
                    chrono::Utc::now(),
                );
            }

            // Should we log bot messages?
            if new_message.author.bot() {
                return Ok(());
            }
            log_event!(
                log_message,
                guild_settings,
                event_in,
                new_message,
                guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::TypingStart { event } => {
            // let cache_http = ctx.http.clone()
            log_event!(
                log_typing_start_noop,
                guild_settings,
                event_in,
                event,
                event.guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::CommandPermissionsUpdate { permission } => {
            log_event!(
                log_command_permissions_update,
                guild_settings,
                event_in,
                permission,
                permission.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::AutoModActionExecution { execution } => {
            log_event!(
                log_automod_command_execution,
                guild_settings,
                event_in,
                execution,
                execution.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::AutoModRuleCreate { rule } => log_event!(
            log_automod_rule_create,
            guild_settings,
            event_in,
            &rule,
            rule.guild_id,
            &ctx,
            event_log,
            event_name
        ),
        FullEvent::AutoModRuleUpdate { rule } => log_event!(
            log_automod_rule_update,
            guild_settings,
            event_in,
            &(event_name.to_string(), rule.clone()),
            rule.guild_id,
            &ctx,
            event_log,
            event_name
        ),
        FullEvent::AutoModRuleDelete { rule } => log_event!(
            log_unimplemented_event,
            guild_settings,
            event_in,
            &(event_name, rule),
            rule.guild_id,
            &ctx,
            event_log,
            event_name
        ),
        FullEvent::CategoryCreate { category } => log_event!(
            log_unimplemented_event,
            guild_settings,
            event_in,
            &(event_name, category),
            category.guild_id(),
            &ctx,
            event_log,
            event_name
        ),
        FullEvent::CategoryDelete { category } => log_event!(
            log_unimplemented_event,
            guild_settings,
            event_in,
            &(event_name, category),
            category.guild_id(),
            &ctx,
            event_log,
            event_name
        ),
        FullEvent::ChannelDelete { channel, messages } => log_event!(
            log_channel_delete,
            guild_settings,
            event_in,
            &(channel, messages),
            channel.guild_id(),
            &ctx,
            event_log,
            event_name
        ),
        FullEvent::ChannelPinsUpdate { pin } => log_event!(
            log_unimplemented_event,
            guild_settings,
            event_in,
            &(event_name, pin),
            pin.guild_id.unwrap_or_default(),
            &ctx,
            event_log,
            event_name
        ),
        FullEvent::ChannelUpdate { old, new } => {
            let guild_id = new.guild_id();
            log_event!(
                log_unimplemented_event,
                guild_settings,
                event_in,
                &(event_name, old, new),
                guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildBanAddition {
            guild_id,
            banned_user,
        } => {
            let log_data: (&str, &GuildId, &User) = (event_name, guild_id, banned_user);
            log_event!(
                log_guild_ban_addition::<&(&str, &GuildId, &User)>,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildBanRemoval {
            guild_id,
            unbanned_user,
        } => {
            let log_data = (event_name, guild_id, unbanned_user);
            log_event!(
                log_guild_ban_removal::<&(&str, &GuildId, &User)>,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        #[cfg(feature = "cache")]
        FullEvent::GuildCreate { guild, is_new } => {
            // Down, or we were removed from it: only an id, and no name to store.
            let GuildCreateGuild::Available(guild) = guild else {
                tracing::info!("guild {} arrived unavailable", guild.id());
                return Ok(());
            };
            if is_new.unwrap_or(false) {
                tracing::warn!("New Guild!!! {}", guild.name);
            }
            match data_global.database_pool.as_ref() {
                Some(p) => {
                    let prefix = data_global
                        .bot_settings
                        .prefix
                        .clone()
                        .unwrap_or(DEFAULT_PREFIX.to_string());
                    let (_, new_guild_settings) = GuildEntity::get_or_create(
                        p,
                        guild.id.get() as i64,
                        guild.name.to_string(),
                        prefix,
                    )
                    .await?;
                    let _ = data_global.insert_guild(guild.id, new_guild_settings).await;
                },
                None => {
                    tracing::error!("No database pool available");
                },
            };
            log_event!(
                log_guild_create,
                guild_settings,
                event_in,
                &(guild, is_new),
                guild.id,
                &ctx,
                event_log,
                event_name
            )
        },
        #[cfg(not(feature = "cache"))]
        FullEvent::GuildCreate { guild, is_new } => {
            log_event!(
                log_guild_create,
                guild_settings,
                event_in,
                &(guild, is_new, guild_settings),
                guild.id,
                &ctx,
                event_log,
                event_name
            )
        },
        #[cfg(feature = "cache")]
        FullEvent::GuildDelete { incomplete, full } => {
            let log_data = (incomplete, full);
            log_event!(
                log_guild_delete_event,
                guild_settings,
                event_in,
                &log_data,
                incomplete.id,
                &ctx,
                event_log,
                event_name
            )
        },
        // #[cfg(not(feature = "cache"))]
        // FullEvent::GuildDelete { incomplete, full } => {
        //     let log_data = (event_name, incomplete, full);
        //     log_event!(
        //         log_unimplemented_event,
        //         guild_settings,
        //         event_in,
        //         &log_data,
        //         &incomplete.id,
        //         &ctx,
        //         event_log,
        //         event_name
        //     )
        // },
        FullEvent::GuildEmojisUpdate {
            guild_id,
            current_state,
        } => {
            let log_data = (event_name, guild_id, current_state);
            log_event!(
                log_unimplemented_event,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildIntegrationsUpdate { guild_id } => {
            let log_data = (event_name, guild_id);
            log_event!(
                log_unimplemented_event,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        // FIXME: Do a better diff of the old and new member data.
        // FIXME: Do we rely always on the cache from serenity or implement
        //        our in for any reason? (probably not needed).
        FullEvent::GuildMemberUpdate {
            old_if_available,
            new,
            event,
        } => {
            // let local_event: GuildMemberUpdateEvent = event.clone();
            let guild_name = event
                .guild_id
                .to_guild_cached(&ctx.cache)
                .map(|x| x.name.clone())
                .unwrap_or_default();
            let guild_settings = data_global.guild_settings_map.read().await.clone();
            let new = new.clone().unwrap();
            let maybe_log_channel = guild_settings
                .get(&new.guild_id)
                .and_then(|x| x.get_join_leave_log_channel())
                .and_then(|room| generic_channel_id(&room).ok());
            let id = new.user.id;
            let description = format!(
                "User: {}\nID: {}\nAccount Created: {}\nJoined: {:?}",
                new.user.name,
                new.user.id,
                new.user.id.created_at(),
                new.joined_at
            );

            let mut avatar_url = new.avatar_url().unwrap_or(
                old_if_available
                    .clone()
                    .map(|x| x.avatar_url().unwrap_or_default())
                    .unwrap_or_default(),
            );
            if avatar_url.is_empty() {
                avatar_url.clone_from(&new.user.avatar_url().unwrap_or_default());
            }
            if avatar_url.is_empty() {
                avatar_url.clone_from(&new.user.default_avatar_url());
            }

            let mut notes = "";
            let mut title: String = String::from("");

            if let Some(old) = old_if_available {
                if old.user.avatar.is_none()
                    || new.user.avatar.is_none()
                    || old.user.avatar.unwrap() != new.user.avatar.unwrap()
                {
                    title = format!("Avatar Updated: {}", new.user.name);
                }
            }

            match (maybe_log_channel, old_if_available) {
                (Some(_), Some(old)) => {
                    if old.pending() && !new.pending() {
                        notes = "Click Verify";
                        title = format!("Member Approved: {}", new.user.name);
                    } else {
                        title = format!("Member Updated: {}", new.user.name);
                    };
                },
                (None, Some(old)) => {
                    if old.pending() && !new.pending() {
                        notes = "Click Verify";
                        title = format!("Member Approved: {}", new.user.name);
                    } else if !title.is_empty() {
                        title = format!("Member Updated: {}", new.user.name);
                    };
                },
                (Some(_), None) => {
                    title = format!("Member Updated: {}", new.user.name);
                },
                _ => {},
            }
            match maybe_log_channel {
                Some(channel_id) => {
                    send_log_embed_thumb(
                        &guild_name,
                        &channel_id,
                        &ctx,
                        &id.to_string(),
                        &title,
                        &description,
                        &avatar_url,
                    )
                    .await?;
                },
                None => {
                    tracing::debug!("No join/leave log channel set for guild {}", new.guild_id);
                    tracing::debug!(title);
                },
            }
            event_log
                .write_log_obj_note_async(event_name, Some(notes), &(old_if_available, new, event))
                .await
        },
        FullEvent::GuildMembersChunk { chunk } => {
            event_log.write_log_obj_async(event_name, chunk).await
        },
        FullEvent::GuildRoleCreate { new } => {
            log_event!(
                log_guild_role_create,
                guild_settings,
                event_in,
                &new,
                new.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildRoleDelete {
            guild_id,
            removed_role_id,
            removed_role_data_if_available,
        } => {
            let log_data = (guild_id, removed_role_id, removed_role_data_if_available);
            log_event!(
                log_guild_role_delete,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        #[cfg(feature = "cache")]
        FullEvent::GuildRoleUpdate {
            old_data_if_available,
            new,
        } => {
            let log_data = (old_data_if_available, new);
            log_event!(
                log_guild_role_update,
                guild_settings,
                event_in,
                &log_data,
                new.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        #[cfg(not(feature = "cache"))]
        FullEvent::GuildRoleUpdate {
            new,
            old_data_if_available,
        } => {
            let log_data = (old_data_if_available, new);
            log_event!(
                log_guild_role_update,
                guild_settings,
                event_in,
                &log_data,
                new.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildScheduledEventCreate { event } => {
            // event_log.write_log_obj_async(event_name, event)
            let log_data = event;
            log_event!(
                log_guild_scheduled_event_create,
                guild_settings,
                event_in,
                &log_data,
                event.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildScheduledEventUpdate { event } => {
            let log_data = event;
            log_event!(
                log_guild_scheduled_event_update,
                guild_settings,
                event_in,
                &log_data,
                event.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildScheduledEventDelete { event } => {
            let log_data = event;
            log_event!(
                log_guild_scheduled_event_delete,
                guild_settings,
                event_in,
                &log_data,
                event.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildScheduledEventUserAdd { subscribed } => {
            let log_data = subscribed;
            log_event!(
                log_guild_scheduled_event_user_add,
                guild_settings,
                event_in,
                &log_data,
                subscribed.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildScheduledEventUserRemove { unsubscribed } => {
            let log_data = unsubscribed;
            log_event!(
                log_guild_scheduled_event_user_remove,
                guild_settings,
                event_in,
                &log_data,
                unsubscribed.guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildStickersUpdate {
            guild_id,
            current_state,
        } => {
            let log_data = current_state;
            log_event!(
                log_guild_stickers_update,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::GuildAuditLogEntryCreate { entry, guild_id } => {
            event_log
                .write_log_obj_async(event_name, &(entry, guild_id))
                .await
        },
        #[cfg(feature = "cache")]
        FullEvent::GuildUpdate {
            old_data_if_available,
            new_data,
        } => {
            let log_data = (old_data_if_available, new_data);
            log_event!(
                log_unimplemented_event,
                guild_settings,
                event_in,
                &log_data,
                new_data.id,
                &ctx,
                event_log,
                event_name
            )
        },
        #[cfg(not(feature = "cache"))]
        FullEvent::GuildUpdate {
            old_data_if_available,
            new_data,
        } => {
            let log_data = (old_data_if_available, new_data);
            log_event!(
                log_unimplemented_event,
                guild_settings,
                event_in,
                &log_data,
                &new_data.id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::IntegrationCreate { integration } => {
            let log_data = integration;
            log_event!(
                log_integration_create,
                guild_settings,
                event_in,
                &log_data,
                integration.guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::IntegrationUpdate { integration } => {
            let log_data = integration;
            log_event!(
                log_integration_update,
                guild_settings,
                event_in,
                &log_data,
                integration.guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::IntegrationDelete {
            integration_id,
            guild_id,
            application_id,
        } => {
            let log_data = &(integration_id, guild_id, application_id);
            log_event!(
                log_integration_delete,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::InteractionCreate { interaction } => {
            // /wallet carries an address: keep it out of the file and the channel
            // (the privacy rule in docs/superpowers/specs/2026-10-21-crack-coin-design.md).
            if interaction_command_name(interaction).is_some_and(kept_out_of_event_log) {
                return Ok(());
            }
            let log_data = interaction;
            let guild_id =
                crate::utils::interaction_to_guild_id(interaction).unwrap_or(GuildId::new(1));
            log_event!(
                log_interaction_create,
                guild_settings,
                event_in,
                &log_data,
                guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::InviteCreate { data } => {
            let log_data = data;
            log_event!(
                log_invite_create,
                guild_settings,
                event_in,
                &log_data,
                data.guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::InviteDelete { data } => {
            log_event!(
                log_invite_delete,
                guild_settings,
                event_in,
                data,
                data.guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::MessageDelete {
            channel_id,
            deleted_message_id,
            guild_id,
        } => {
            if let Some(guild_id) = guild_id {
                forget_bot_messages(&data_global.id_cache_map, *guild_id, &[*deleted_message_id]);
            }
            let log_data = (channel_id, deleted_message_id, guild_id);
            log_event!(
                log_message_delete,
                guild_settings,
                event_in,
                &log_data,
                guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::MessageDeleteBulk {
            channel_id,
            multiple_deleted_messages_ids,
            guild_id,
        } => {
            if let Some(guild_id) = guild_id {
                forget_bot_messages(
                    &data_global.id_cache_map,
                    *guild_id,
                    multiple_deleted_messages_ids,
                );
            }
            event_log
                .write_obj(&(channel_id, multiple_deleted_messages_ids, guild_id))
                .await
        },
        #[cfg(not(feature = "cache"))]
        FullEvent::MessageUpdate {
            old_if_available,
            new,
            event,
        } => {
            if new.as_ref().map(|x| x.author.bot).unwrap_or(false)
                || old_if_available
                    .as_ref()
                    .map(|x| x.author.bot)
                    .unwrap_or(false)
            {
                return Ok(());
            }
            let log_data: (
                &Option<serenity::model::prelude::Message>,
                &Option<serenity::model::prelude::Message>,
                &serenity::model::prelude::MessageUpdateEvent,
            ) = (old_if_available, new, event);
            log_event!(
                log_message_update,
                guild_settings,
                event_in,
                &log_data,
                &event.guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
        },
        #[cfg(feature = "cache")]
        FullEvent::MessageUpdate {
            old_if_available,
            event,
        } => {
            // An edit restarts `/clean`'s clock on one of the bot's messages.
            // Only those are remembered, so any other id is ignored.
            if let Some(guild_id) = event.message.guild_id {
                touch_bot_message(
                    &data_global.id_cache_map,
                    guild_id,
                    event.message.id,
                    chrono::Utc::now(),
                );
            }
            let new = Some(event.message.clone());
            if new.as_ref().map(|x| x.author.bot()).unwrap_or(false)
                || old_if_available
                    .as_ref()
                    .map(|x| x.author.bot())
                    .unwrap_or(false)
            {
                return Ok(());
            }
            let log_data: (
                &Option<serenity::model::prelude::Message>,
                &Option<serenity::model::prelude::Message>,
                &serenity::model::prelude::MessageUpdateEvent,
            ) = (old_if_available, &new, event);
            log_event!(
                log_message_update,
                guild_settings,
                event_in,
                &log_data,
                event.message.guild_id.unwrap_or_default(),
                &ctx,
                event_log,
                event_name
            )
            // event_log.write_log_obj_async(event_name, &(old_if_available, new, event))
        },
        FullEvent::ReactionAdd { add_reaction, .. } => {
            log_event!(
                log_reaction_add,
                guild_settings,
                event_in,
                add_reaction,
                add_reaction.guild_id.unwrap_or_default(),
                ctx,
                event_log,
                event_name
            )
        },
        FullEvent::ReactionRemove {
            removed_reaction, ..
        } => {
            log_event!(
                log_reaction_remove,
                guild_settings,
                event_in,
                removed_reaction,
                removed_reaction.guild_id.unwrap_or_default(),
                ctx,
                event_log,
                event_name
            )
        },
        FullEvent::ReactionRemoveAll {
            channel_id,
            removed_from_message_id,
            guild_id,
            ..
        } => {
            event_log
                .write_log_obj_async(event_name, &(channel_id, removed_from_message_id, guild_id))
                .await
        },
        FullEvent::Ready { data_about_bot } => {
            tracing::info!("{} is connected!", data_about_bot.user.name);
            event_log
                .write_log_obj_async(event_name, data_about_bot)
                .await
        },
        FullEvent::Resume { event } => event_log.write_log_obj_async(event_name, event).await,
        FullEvent::StageInstanceCreate { stage_instance } => {
            event_log
                .write_log_obj_async(event_name, stage_instance)
                .await
        },
        FullEvent::StageInstanceDelete { stage_instance } => {
            event_log
                .write_log_obj_async(event_name, stage_instance)
                .await
        },
        FullEvent::StageInstanceUpdate { stage_instance } => {
            event_log
                .write_log_obj_async(event_name, stage_instance)
                .await
        },
        FullEvent::ThreadCreate { thread, .. } => {
            event_log.write_log_obj_async(event_name, thread).await
        },
        FullEvent::ThreadDelete {
            thread,

            full_thread_data: _,
        } => event_log.write_log_obj_async(event_name, thread).await,
        FullEvent::ThreadListSync { thread_list_sync } => {
            event_log
                .write_log_obj_async(event_name, thread_list_sync)
                .await
        },
        FullEvent::ThreadMemberUpdate { thread_member } => {
            event_log
                .write_log_obj_async(event_name, thread_member)
                .await
        },
        FullEvent::ThreadMembersUpdate {
            thread_members_update,
        } => {
            event_log
                .write_log_obj_async(event_name, thread_members_update)
                .await
        },
        FullEvent::ThreadUpdate { old, new } => {
            event_log.write_log_obj_async(event_name, &(old, new)).await
        },
        // FullEvent::Unknown { name, raw } => event_log.write_log_obj_async(event_name, &(name, raw)),
        FullEvent::UserUpdate { old_data, new } => {
            let log_data = (old_data, new);
            let guild_id = new.member.as_ref().unwrap().guild_id.unwrap();
            log_event!(
                log_user_update,
                guild_settings,
                event_in,
                &log_data,
                guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::VoiceServerUpdate { event } => {
            event_log.write_log_obj_async(event_name, event).await
        },
        FullEvent::VoiceChannelStatusUpdate {
            old,
            status,
            id,
            guild_id,
        } => {
            let log_data = (old, status, &id.widen(), guild_id);
            log_event!(
                log_voice_channel_status_update,
                guild_settings,
                event_in,
                &log_data,
                *guild_id,
                &ctx,
                event_log,
                event_name
            )
        },
        FullEvent::WebhookUpdate {
            guild_id,
            belongs_to_channel_id,
        } => {
            event_log
                .write_obj(&(guild_id, belongs_to_channel_id))
                .await
        },
        FullEvent::CacheReady { guilds } => {
            tracing::info!(
                "{}: {}",
                full_event_name(event_in).bright_green(),
                guilds.len()
            );
            Ok(())
        },
        _ => {
            tracing::info!("{}", full_event_name(event_in).bright_green());
            Ok(())
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        get_channel_id, get_log_channel, is_ignored, kept_out_of_event_log, log_channel_for,
    };
    use crate::guild::settings::GuildSettings;
    use crack_types::discord::ToRef;
    use poise::serenity_prelude::{GenericChannelId, GuildId};

    fn room(n: u64) -> crack_model::RoomRef {
        GenericChannelId::new(n).to_ref()
    }

    #[test]
    fn an_event_in_an_ignored_channel_is_not_logged() {
        let settings = GuildSettings::new(GuildId::new(1).to_ref(), None, None);
        assert!(is_ignored(
            &settings,
            GenericChannelId::new(1165246445654388746)
        ));
        assert!(!is_ignored(&settings, GenericChannelId::new(1)));
    }

    fn logging(all: u64, join_leave: Option<u64>, server: Option<u64>) -> GuildSettings {
        let mut settings = GuildSettings::new(GuildId::new(1).to_ref(), None, None);
        settings.set_all_log_channel(room(all));
        if let Some(c) = join_leave {
            settings.set_join_leave_log_channel(room(c));
        }
        if let Some(c) = server {
            settings
                .log_settings
                .as_mut()
                .unwrap()
                .set_server_log_channel(room(c));
        }
        settings
    }

    fn member_added() -> poise::serenity_prelude::FullEvent {
        poise::serenity_prelude::FullEvent::GuildMemberAddition {
            new_member: poise::serenity_prelude::Member::default(),
        }
    }

    fn guild_created() -> poise::serenity_prelude::FullEvent {
        poise::serenity_prelude::FullEvent::GuildCreate {
            guild: poise::serenity_prelude::GuildCreateGuild::Available(Default::default()),
            is_new: Some(true),
        }
    }

    #[test]
    fn joins_and_leaves_prefer_their_own_channel() {
        let own = logging(10, Some(20), None);
        assert_eq!(log_channel_for(&own, &member_added()), Some(room(20)));
        let fallback = logging(10, None, None);
        assert_eq!(log_channel_for(&fallback, &member_added()), Some(room(10)));
    }

    #[test]
    fn server_events_prefer_the_server_channel() {
        let own = logging(10, None, Some(30));
        assert_eq!(log_channel_for(&own, &guild_created()), Some(room(30)));
        let fallback = logging(10, None, None);
        assert_eq!(log_channel_for(&fallback, &guild_created()), Some(room(10)));
    }

    #[test]
    fn messages_go_to_the_all_channel() {
        let settings = logging(10, Some(20), Some(30));
        let message = poise::serenity_prelude::FullEvent::Message {
            new_message: poise::serenity_prelude::Message::default(),
        };
        assert_eq!(log_channel_for(&settings, &message), Some(room(10)));
    }

    #[tokio::test]
    async fn the_log_channel_lookups_read_the_guilds_settings() {
        use crate::guild::operations::GuildSettingsOperations;
        let data = std::sync::Arc::new(crate::Data::default());
        let g = GuildId::new(1);
        assert_eq!(get_log_channel("all", g, data.clone()).await, None);
        data.set_guild_settings(g, logging(10, None, None)).await;
        assert_eq!(
            get_log_channel("all", g, data.clone()).await,
            Some(GenericChannelId::new(10))
        );
        let event = guild_created();
        assert_eq!(
            get_channel_id(&data.guild_settings_map, g, &event)
                .await
                .unwrap(),
            GenericChannelId::new(10)
        );
        assert!(
            get_channel_id(&data.guild_settings_map, GuildId::new(2), &event)
                .await
                .is_err(),
            "a guild without settings has no log channel"
        );
        // The default ignored channel is refused as a log target.
        data.set_guild_settings(g, logging(1165246445654388746, None, None))
            .await;
        assert!(get_channel_id(&data.guild_settings_map, g, &event)
            .await
            .is_err());
    }

    #[test]
    fn test_log_channel_for() {
        let mut settings = GuildSettings::new(GuildId::new(123).to_ref(), None, None);
        settings.set_all_log_channel(GenericChannelId::new(123).to_ref());
        let event = poise::serenity_prelude::FullEvent::GuildCreate {
            guild: poise::serenity_prelude::GuildCreateGuild::Available(Default::default()),
            is_new: Some(true),
        };
        assert_eq!(
            log_channel_for(&settings, &event),
            Some(GenericChannelId::new(123).to_ref())
        );
    }

    #[test]
    fn only_wallet_is_kept_out_of_the_event_log() {
        assert!(kept_out_of_event_log("wallet"));
        for other in ["play", "credits", "economy"] {
            assert!(!kept_out_of_event_log(other), "{other}");
        }
    }
}
