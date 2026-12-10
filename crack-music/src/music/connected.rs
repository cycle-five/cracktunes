//! Which voice channel is a user in. (Whether the bot is connected is
//! `Voice::channel`, in `music::voice`.)

use crack_common::errors::{CrackedError, Error};
use serenity::all::{ChannelId, Guild, UserId};

/// Get the voice channel a user is in within a guild.
/// # Errors
/// * If the user is not in a voice channel in the guild.
pub fn get_voice_channel_for_user(guild: &Guild, user_id: &UserId) -> Result<ChannelId, Error> {
    guild
        .voice_states
        .get(user_id)
        .and_then(|voice_state| voice_state.channel_id)
        .ok_or(CrackedError::NotConnected.into())
}

#[cfg(test)]
mod test {
    use serenity::all::{Guild, UserId};

    #[test]
    fn test_get_voice_channel_for_user() {
        let guild = Guild::default();
        let user_id = UserId::new(1);

        assert!(super::get_voice_channel_for_user(&guild, &user_id).is_err());
    }
}
