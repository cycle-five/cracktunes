use std::sync::OnceLock;

use crate::guild::operations::GuildSettingsOperations;
use crate::{
    messaging::{message::CrackedMessage, messages::UNKNOWN},
    utils::send_reply,
    Context, CrackedError, Error,
};

/// The commit this binary was built from. The binary's own build script knows
/// it, so the binary sets it; one here would recompile crack-core every commit.
static BUILD_HASH: OnceLock<&'static str> = OnceLock::new();

/// Record the commit `/version` reports. The first call wins.
pub fn set_build_hash(hash: &'static str) {
    let _ = BUILD_HASH.set(hash);
}

/// What `/version` answers.
fn version_message() -> CrackedMessage {
    CrackedMessage::Version {
        current: env!("CARGO_PKG_VERSION").to_owned(),
        hash: (*BUILD_HASH.get().unwrap_or(&UNKNOWN)).to_owned(),
    }
}

/// Get the build version of this bot.
#[poise::command(category = "Utility", slash_command, prefix_command)]
pub async fn version(ctx: Context<'_>) -> Result<(), Error> {
    version_internal(ctx).await
}

/// Get the build version of this bot, internal function.
pub async fn version_internal(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let reply_with_embed = ctx.data().get_reply_with_embed(guild_id).await;
    let _ = send_reply(&ctx, version_message(), reply_with_embed).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{set_build_hash, version_message};

    #[test]
    fn version_names_the_commit_the_binary_was_built_from() {
        set_build_hash("48a0b700");
        let text = version_message().to_string();
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
        assert!(text.contains("48a0b700"), "{text}");
    }
}
