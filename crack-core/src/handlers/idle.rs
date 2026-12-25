use self::serenity::async_trait;
use crack_music::music::playing::any_track_playing;
use poise::serenity_prelude as serenity;
use songbird::{Event, EventContext, EventHandler};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use crate::messaging::courier::{self, Destination};
use crate::messaging::message::CrackedMessage;
use crate::messaging::messages::IDLE_ALERT;
use crate::messaging::render::RenderCx;
use crate::music::PlaybackOwner;

/// Handler for the idle event.
pub struct IdleHandler {
    pub serenity_ctx: Arc<serenity::Context>,
    pub guild_id: serenity::GuildId,
    pub channel_id: serenity::GenericChannelId,
    pub limit: usize,
    pub count: Arc<AtomicUsize>,
    pub no_timeout: Arc<AtomicBool>,
}
use songbird::error::JoinError;

/// Whether an idle bot leaves now. `count` is the idle seconds counted before
/// this tick. A premium server (`no_timeout`) never times out, so it never sees
/// `IDLE_ALERT`; a `limit` of 0 means the timeout is off.
#[must_use]
pub fn times_out(no_timeout: bool, limit: usize, count: usize) -> bool {
    !no_timeout && limit > 0 && count >= limit
}

/// What the handler does once the idle alert has been posted (or not): a
/// failed post cancels the handler (`post` has logged why); a delivered one
/// carries on.
#[must_use]
fn after_alert(posted: Option<(serenity::GenericChannelId, serenity::MessageId)>) -> Option<Event> {
    match posted {
        Some(_) => None,
        None => Some(Event::Cancel),
    }
}

/// TODO: Add metrics
/// Implement handler for the idle event.
#[async_trait]
impl EventHandler for IdleHandler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let data = self.serenity_ctx.data::<crate::Data>();
        let EventContext::Track(_) = ctx else {
            return None;
        };

        // A voice game is silent on purpose between rounds: a `/gp` submission
        // window can run for ten minutes with nothing playing, and a Finish the
        // Lyrics round waits for guesses. Either otherwise reads as an idle bot
        // and disconnects mid-round, taking the game with it.
        if data.playback_owner(self.guild_id) != PlaybackOwner::Free {
            self.count.store(0, Ordering::Relaxed);
            return None;
        }

        // tracing::warn!("IdleHandler: {:?}", len(track_list));
        // tracing::warn!("Guild ID: {:?}", self.guild_id);

        // let handler = match manager.get(self.guild_id) {
        //     Some(call) => call,
        //     None => return Some(Event::Cancel),
        // };

        // Any playing track counts, whether in the queue or beside it. While
        // Lavalink holds the voice, songbird plays nothing: the queue says
        // whether its current track (on Lavalink) is playing.
        let bot_is_playing = any_track_playing(ctx) || {
            data.voices.of(self.guild_id).is_lent() && {
                let queue = data.queues.get(self.guild_id);
                queue.has_current() && !queue.paused()
            }
        };

        // if there's a track playing, then reset the counter
        if bot_is_playing {
            self.count.store(0, Ordering::Relaxed);
            return None;
        }
        // tracing::warn!(
        //     "is_playing: {:?}, time_not_playing: {:?}",
        //     bot_is_playing,
        //     self.count.load(Ordering::Relaxed)
        // );

        let no_timeout = self.no_timeout.load(Ordering::Relaxed);
        // Count only while a timeout can happen, as before: premium and a zero
        // limit leave the counter alone.
        let count = if no_timeout || self.limit == 0 {
            0
        } else {
            self.count.fetch_add(60, Ordering::Relaxed)
        };
        if times_out(no_timeout, self.limit, count) {
            let disconnected = {
                // A walk-on or a voice game can begin while the idle timer ticks.
                let _turn = data.economy.try_theme_guard(self.guild_id)?;
                if data.playback_owner(self.guild_id) != PlaybackOwner::Free {
                    self.count.store(0, Ordering::Relaxed);
                    return None;
                }
                crate::music::disconnect::disconnect(
                    &data.music_data(),
                    self.guild_id,
                    crate::music::audit::Actor::bot(crate::music::audit::BotReason::IdleTimeout),
                )
                .await
            };
            match disconnected {
                Ok(_) => {
                    crate::messaging::status::show_finished(
                        &data,
                        self.serenity_ctx.http.clone(),
                        self.serenity_ctx.cache.clone(),
                        self.guild_id,
                    )
                    .await;
                    let transport = crate::messaging::status::DiscordTransport {
                        http: self.serenity_ctx.http.clone(),
                        cache: self.serenity_ctx.cache.clone(),
                    };
                    let sent = courier::post(
                        &data,
                        &transport,
                        Destination::Channel(self.channel_id),
                        &CrackedMessage::Other(IDLE_ALERT.to_owned()),
                        &RenderCx::now(),
                    )
                    .await;
                    if let Some(event) = after_alert(sent) {
                        return Some(event);
                    }
                },
                Err(JoinError::NoCall) => {
                    tracing::warn!("No call found for guild: {:?}", self.guild_id);
                    return Some(Event::Cancel);
                },
                Err(e) => {
                    tracing::error!("Error removing bot from voice channel: {:?}", e);
                    return Some(Event::Cancel);
                },
            };
        }
        None
    }
}

#[cfg(test)]
mod test {
    use super::{after_alert, times_out};
    use poise::serenity_prelude::{GenericChannelId, MessageId};
    use songbird::Event;

    #[test]
    fn an_undelivered_idle_alert_cancels_the_handler() {
        assert!(matches!(after_alert(None), Some(Event::Cancel)));
    }

    #[test]
    fn a_delivered_idle_alert_carries_on() {
        let posted = Some((GenericChannelId::new(1), MessageId::new(2)));
        assert!(after_alert(posted).is_none());
    }

    #[test]
    fn premium_never_times_out() {
        assert!(!times_out(true, 600, 0));
        assert!(!times_out(true, 600, 600));
        assert!(!times_out(true, 600, usize::MAX));
    }

    #[test]
    fn free_times_out_once_idle_reaches_the_limit() {
        assert!(!times_out(false, 600, 540));
        assert!(times_out(false, 600, 600));
        assert!(times_out(false, 600, 660));
    }

    #[test]
    fn a_zero_limit_never_times_out() {
        assert!(!times_out(false, 0, 10_000));
    }
}
