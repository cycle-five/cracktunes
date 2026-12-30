use crate::music::from_ctx::OpCxFromCtx;
use crate::{
    commands::{cmd_check_music, music_utils::deferred_if_slow},
    errors::CrackedError,
    messaging::courier,
    music::ops::{self, OpCx},
    Context, Error,
};

/// Stop the current track and clear the queue.
#[poise::command(
    category = "Music",
    check = "cmd_check_music",
    slash_command,
    prefix_command,
    guild_only
)]
pub async fn stop(ctx: Context<'_>) -> Result<(), Error> {
    let cx = OpCx::from_ctx(&ctx)?;
    // A guild a game owns refuses here (GameInProgress), the same refusal
    // GP_BLOCKED_COMMANDS gives earlier and more kindly.
    let done = deferred_if_slow(ctx, ops::stop(&cx))
        .await
        .map_err(CrackedError::from)?;
    // The lease is gone by now: `stop_queue` fires `TrackEvent::End`, and the
    // track-end handler awaits `lock_queue`, so the reply must not hold it.
    courier::reply(ctx, done.outcome().message()).await?;
    // Idempotent with the track end `stop_queue` fires: both land on Finished.
    done.settle_now(&cx).await;
    Ok(())
}
