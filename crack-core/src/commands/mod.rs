pub mod admin;
#[cfg(feature = "crack-bf")]
pub mod bf;
pub mod economy;
pub mod help;
pub mod modlog;
pub mod music;
pub mod music_utils;
#[cfg(feature = "crack-osint")]
pub mod osint;
pub mod permissions;
pub mod playlist;
pub mod premium;
pub mod register;
pub mod registration;
pub mod rooms;
pub mod status;
//pub mod settings;
pub mod utility;

//pub use admin::commands;
#[cfg(feature = "crack-bf")]
pub use bf::bf;
pub use help::sub_help;
pub use music::{resume_internal, roll_n_d};
pub use music_utils::{do_join, voice_or_join_author};
#[cfg(feature = "crack-osint")]
pub use osint::osint;
pub use permissions::cmd_check_music;
pub use register::register_application_commands_buttons_cracked;
//pub use settings::*;
pub use utility::uptime_internal;

pub use crate::errors::CrackedError;
use dashmap;
use serenity::all::Message;

pub type MessageResult = Result<Message, CrackedError>;
pub type EmptyResult = Result<(), crate::Error>;

use crate::{Context, Error};
use std::borrow::Cow;

pub trait ConvertToEmptyResult {
    fn convert(self) -> EmptyResult;
}

impl ConvertToEmptyResult for MessageResult {
    fn convert(self) -> EmptyResult {
        self.map(|_| ()).map_err(|e| e.into())
    }
}

/// Return all the commands that are available in the bot.
pub fn all_commands() -> Vec<crate::Command> {
    vec![
        register(),
        premium::premium(),
        status::status(),
        playlist::playlist(),
        #[cfg(feature = "crack-bf")]
        bf(),
        #[cfg(feature = "crack-osint")]
        osint(),
    ]
    .into_iter()
    //.chain(help::help_commands())
    .chain(music::music_commands())
    //.chain(music::game_commands())
    .chain(music::gp_commands())
    .chain(cfg!(feature = "crack-music").then(music::finish_lyrics::finishlyrics))
    .chain(cfg!(feature = "crack-music").then(music::connections::connections))
    .chain(utility::utility_commands())
    .chain(rooms::commands())
    .chain(modlog::commands())
    .chain(economy::commands())
    //.chain(settings::commands())
    //.chain(admin::commands())
    .collect()
}

/// The full command list, as the tests check it is registrable.
///
/// Startup does not call this: it syncs [`commands_for`]`(mode)` through the
/// mode's `global_commands` (everything in `Global`, only `/register` in
/// `Manual`).
///
/// Delegates to [`all_commands`] on purpose: this list and the framework's
/// dispatch list must be the same set. A slash command registered but absent
/// from the framework silently does nothing when invoked, and one in the
/// framework but unregistered can never be invoked at all.
pub fn commands_to_register() -> Vec<crate::Command> {
    all_commands()
}

/// The commands the framework dispatches in the given registration mode.
///
/// The set is always [`all_commands`]. In `Manual` mode `/register` is the one
/// command every server can reach before opting in, so it needs a gate a
/// server moderator can pass: Manage Server instead of Administrator.
pub fn commands_for(mode: registration::CommandRegistration) -> Vec<crate::Command> {
    use poise::serenity_prelude::Permissions;
    let mut commands = all_commands();
    if mode == registration::CommandRegistration::Manual {
        for command in commands
            .iter_mut()
            .filter(|c| c.name == registration::REGISTER_COMMAND_NAME)
        {
            command.required_permissions = Permissions::MANAGE_GUILD;
            command.default_member_permissions = Permissions::MANAGE_GUILD;
        }
    }
    commands
}

pub fn all_command_names() -> Vec<Cow<'static, str>> {
    all_commands().into_iter().map(|c| c.name).collect()
}

pub fn all_commands_map() -> dashmap::DashMap<Cow<'static, str>, crate::Command> {
    all_commands()
        .into_iter()
        .map(|c| (c.name.clone(), c))
        .collect::<dashmap::DashMap<_, _>>()
}

// use poise::serenity_prelude as serenity;
// /// Collects all commands into a [`Vec<serenity::CreateCommand>`] builder, which can be used
// /// to register the commands on Discord
// ///
// /// Also see [`register_application_commands_buttons`] for a ready to use register command
// ///
// /// ```rust,no_run
// /// # use poise::serenity_prelude as serenity;
// /// # async fn foo(ctx: poise::Context<'_, (), ()>) -> Result<(), serenity::Error> {
// /// let commands = &ctx.framework().options().commands;
// /// let create_commands = poise::builtins::create_application_commands_minus_help(commands);
// ///
// /// serenity::Command::set_global_commands(ctx, create_commands).await?;
// /// # Ok(()) }
// /// ```
// pub fn create_application_commands_minus_help<U, E>(
//     commands: &[poise::Command<U, E>],
// ) -> Vec<serenity::CreateCommand> {
//     /// We decided to extract context menu commands recursively, despite the subcommand hierarchy
//     /// not being preserved. Because it's more confusing to just silently discard context menu
//     /// commands if they're not top-level commands.
//     /// https://discord.com/channels/381880193251409931/919310428344029265/947970605985189989
//     fn recursively_add_context_menu_commands<U, E>(
//         builder: &mut Vec<serenity::CreateCommand>,
//         command: &poise::Command<U, E>,
//     ) {
//         if let Some(context_menu_command) = command.create_as_context_menu_command() {
//             builder.push(context_menu_command);
//         }
//         for subcommand in &command.subcommands {
//             if subcommand.name != "help" {
//                 recursively_add_context_menu_commands(builder, subcommand);
//             }
//         }
//     }

//     let mut commands_builder = Vec::with_capacity(commands.len());
//     for command in commands {
//         if let Some(slash_command) = command.create_as_slash_command() {
//             commands_builder.push(slash_command);
//         }
//         recursively_add_context_menu_commands(&mut commands_builder, command);
//     }
//     commands_builder
// }

/// Interactively register bot commands.
///
/// `ADMINISTRATOR` is the `Global` mode gate; `commands_for` replaces it with
/// `MANAGE_GUILD` in `Manual` mode.
#[poise::command(
    category = "Admin",
    guild_only,
    slash_command,
    prefix_command,
    required_permissions = "ADMINISTRATOR"
)]
pub async fn register(ctx: Context<'_>) -> Result<(), Error> {
    register_application_commands_buttons_cracked(
        ctx,
        ctx.data().bot_settings.command_registration,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::commands_to_register;

    /// A slash command that takes arguments must not also have subcommands.
    ///
    /// poise registers a command's parameters only when it has no subcommands
    /// (`create_as_slash_command`), and Discord cannot invoke the parent of a
    /// subcommand anyway. So the arguments are dropped: `/summonchannel` was
    /// registered with no option at all, because of a prefix-only `help`
    /// subcommand, and nobody could tell it which channel.
    #[test]
    fn no_slash_command_loses_its_arguments_to_subcommands() {
        fn check(command: &crate::Command, path: &str, lost: &mut Vec<String>) {
            let path = format!("{path}/{}", command.name);
            if command.slash_action.is_some()
                && !command.parameters.is_empty()
                && !command.subcommands.is_empty()
            {
                lost.push(path.clone());
            }
            for sub in &command.subcommands {
                check(sub, &path, lost);
            }
        }
        let mut lost = Vec::new();
        for command in commands_to_register() {
            check(&command, "", &mut lost);
        }
        assert!(lost.is_empty(), "arguments never registered: {lost:?}");
    }

    /// The block is matched on the qualified name, so an entry that names no
    /// command, or one that runs no check, blocks nothing.
    #[test]
    fn every_blocked_command_is_registered_and_checked() {
        let commands = commands_to_register();
        for blocked in super::music::gp::GP_BLOCKED_COMMANDS {
            let mut words = blocked.split(' ');
            let first = words.next().unwrap_or_default();
            let found = words.fold(
                commands.iter().find(|c| c.name == first),
                |command, word| command?.subcommands.iter().find(|c| c.name == word),
            );
            assert!(
                found.is_some_and(|c| !c.checks.is_empty()),
                "{blocked} is blocked but is no registered command with a check"
            );
        }
    }

    /// Every command we register must be invocable as a slash or context-menu
    /// command.
    ///
    /// The bot runs without the MESSAGE_CONTENT intent, so a prefix-only
    /// command is unreachable in practice: message content is empty unless the
    /// message mentions the bot. This is the check that turns "nobody can call
    /// it and nobody notices" into a failing test.
    #[test]
    fn every_registered_command_is_reachable() {
        let unreachable: Vec<String> = commands_to_register()
            .iter()
            .filter(|c| {
                c.create_as_slash_command().is_none()
                    && c.create_as_context_menu_command().is_none()
            })
            .map(|c| c.name.to_string())
            .collect();

        assert!(
            unreachable.is_empty(),
            "prefix-only commands cannot be invoked without the MESSAGE_CONTENT \
             intent; add `slash_command` to: {unreachable:?}"
        );
    }
}
