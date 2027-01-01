//! Aux Anonymous, the party game (`/aa`). It began as Guilty Pleasure (`/gp`),
//! which is why the code, the tables and the stored audit rows say `gp`; the old
//! command still works.
//!
//! Each round the bot posts a prompt from [`gp_prompts`](super::gp_prompts) and opens a timed
//! window for everyone in the voice channel to secretly submit a song. The
//! round's songs then play back-to-back: guess the submitter from a dropdown,
//! 👍 the ones you like, and the submitter is revealed when the song ends.
//! Scores live in memory for the duration of the game, and are written to
//! Postgres at each submission and each song's end so a restart does not end
//! the game -- see [`gp_persist`](super::gp_persist).

mod commands;
mod data_impl;
mod lobby;
mod playback;
mod statistic;
mod wrong_prompt;

pub use commands::{gp, gp_full_name, gp_old_name, GpCategoryChoice, GpRevealChoice};
pub use crack_gp::gp::{
    gp_post, now, GpCard, GpClip, GpData, GpGame, GpPhase, GpPlayed, GpReveal, GpSubmitOutcome,
    GpTrackStart, GpWindowOpened, GP_BLOCKED_COMMANDS, GP_CUSTOM_ID_PREFIX, GP_DEAD_LINK,
    GP_MIN_PLAYED, GP_PARK_GRACE_SECS, GP_RESUME_WINDOW_SECS, STAT_CUSTOM_ID_PREFIX,
};
pub(in crate::commands::music) use playback::gp_voice_players;
pub use playback::{
    gp_advance_track, gp_after_close, gp_open_round, gp_play_track, gp_spawn_window_timer_secs,
    handle_gp_component, GpPlayback,
};
pub(crate) use statistic::handle_stat_component;
pub use wrong_prompt::{gp_open_wrong_prompt_ballot, gp_resume_wrong_prompt_submission};

#[cfg(test)]
mod test_delivery;
#[cfg(test)]
mod test_glue;
