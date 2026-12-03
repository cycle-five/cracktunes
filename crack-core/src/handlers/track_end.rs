use crate::{
    errors::CrackedError,
    guild::operations::GuildSettingsOperations,
    messaging::{
        courier::{self, Destination},
        interface::{create_nav_btns, create_queue_embed},
        message::CrackedMessage,
        messages::{AUTOPLAY_NEEDS_MUSICRECO, AUTOPLAY_STOPPED},
        render::{RenderCx, Rendered},
        status::DiscordTransport,
        track_failed,
        transport::Transport,
    },
    music::autoplay,
    music::query::NewQueryType,
    music::queue::{enqueue_input_back, pause_queue, preload_from_metadata},
    music::{track_data::track_data, PlaybackOwner},
    utils::{calculate_num_pages, forget_queue_message, get_track_handle_metadata},
    Data, //, Error,
};
use ::serenity::{
    all::{Cache, GenericChannelId},
    async_trait,
    http::Http,
    model::id::GuildId,
};
use crack_metrics::EndOutcome;
use crack_types::NewAuxMetadata;
use crack_types::QueryType;
use songbird::{tracks::TrackHandle, Call, Event, EventContext, EventHandler};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Handler for the end of a track event.
// This needs enough context to be able to send messages to the appropriate
// channels for the music player.
pub struct TrackEndHandler {
    pub guild_id: GuildId,
    pub data: Arc<Data>,
    pub cache: Arc<Cache>,
    pub http: Arc<Http>,
    pub call: Arc<Mutex<Call>>,
}

// use crate::commands::play_utils::queue_track_ready_front;
// use crate::commands::play_utils::ready_query2;
pub struct ModifyQueueHandler {
    pub guild_id: GuildId,
    pub data: Arc<Data>,
    pub http: Arc<Http>,
    pub cache: Arc<Cache>,
    pub call: Arc<Mutex<Call>>,
}

use songbird::tracks::PlayMode;
use songbird::tracks::TrackState;
type TrackStates<'a> = &'a [(&'a TrackState, &'a TrackHandle)];

pub struct TrackStatesUnion {
    pub playing: bool,
    pub paused: bool,
    pub stopped: bool,
    pub errored: bool,
    pub end: bool,
}

fn get_track_states_union(track_states: TrackStates) -> TrackStatesUnion {
    let mut union = TrackStatesUnion {
        playing: false,
        paused: false,
        stopped: false,
        errored: false,
        end: false,
    };

    for (state, _) in track_states.iter() {
        match state.playing {
            PlayMode::Play => union.playing = true,
            PlayMode::Pause => union.paused = true,
            PlayMode::Stop => union.stopped = true,
            PlayMode::End => union.end = true,
            PlayMode::Errored(_) => union.errored = true,
            _ => (),
        }
    }

    union
}

/// How a queue track ended, for the playback metrics.
///
/// A skip or stop ends the track with [`PlayMode::Stop`] (songbird's
/// `TrackQueue::skip` calls `stop_current`); a natural end is `End`.
fn end_outcome(mode: &PlayMode) -> EndOutcome {
    match mode {
        PlayMode::Errored(_) => EndOutcome::Errored,
        PlayMode::Stop => EndOutcome::Skipped,
        // `End`, and anything still running or paused (songbird's enum is
        // non-exhaustive): the track simply ran its course.
        _ => EndOutcome::Finished,
    }
}

/// The tracks a track end is about, less any walk-on theme. A theme is
/// mixed over the queue, not part of it, so its end is not the queue moving
/// on. Each theme track seen is forgotten (a track ends once) and left out.
/// `None` when every track was a theme: the handler then does nothing.
pub(crate) fn without_themes<T: Copy>(
    economy: &crate::economy::registry::EconomyRegistry,
    tracks: &[T],
    uuid: impl Fn(&T) -> uuid::Uuid,
) -> Option<Vec<T>> {
    let queue: Vec<T> = tracks
        .iter()
        .filter(|t| !economy.take_theme_track(uuid(t)))
        .copied()
        .collect();
    let only_themes = queue.is_empty() && !tracks.is_empty();
    (!only_themes).then_some(queue)
}

/// What the status message shows after a track ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackEndStatus {
    /// Another track is up: show it.
    NowPlaying,
    /// Nothing is next and autoplay is off.
    Finished,
    /// Nothing is next and autoplay is on: ask for a recommendation.
    Autoplay,
    /// A voice game owns playback.
    Nothing,
}

/// Decide [`TrackEndStatus`] from the three facts that matter.
pub fn track_end_status(game_active: bool, next_exists: bool, autoplay: bool) -> TrackEndStatus {
    if game_active {
        TrackEndStatus::Nothing
    } else if next_exists {
        TrackEndStatus::NowPlaying
    } else if autoplay {
        TrackEndStatus::Autoplay
    } else {
        TrackEndStatus::Finished
    }
}

/// Event handler to handle the end of a track.
#[async_trait]
impl EventHandler for TrackEndHandler {
    async fn act(&self, event_ctx: &EventContext<'_>) -> Option<Event> {
        // 🔑 First: a walk-on theme ending is not the queue moving on. Played
        // beside the queue, it ends here like any track, and would otherwise
        // forget the skip votes, autopause the music it was mixed over,
        // report a failure, start autoplay and redraw the status. Only the
        // queue's tracks go on from here.
        let tracks = match event_ctx {
            EventContext::Track(tracks) => {
                let mut queue_tracks =
                    without_themes(&self.data.economy, tracks, |(_, handle)| handle.uuid())?;
                // A private clip can end after its game has released playback.
                queue_tracks.retain(|(_, handle)| !track_data(handle).is_private_clip());
                if !tracks.is_empty() && queue_tracks.is_empty() {
                    return None;
                }
                queue_tracks
            },
            _ => Vec::new(),
        };
        for (state, _) in &tracks {
            crack_metrics::track_ended(end_outcome(&state.playing));
        }
        // 🪤 These five were ERROR (#512) -- leftover printf debugging, not
        // failures. The rest of this function already uses `trace!` for its
        // progress and `warn!` for real problems, which is what made them
        // stand out. At five lines per track ending per guild, with a `/gp`
        // game ending tracks in a loop, they were most of what a genuine
        // ERROR had to be found among.
        tracing::trace!("TrackEndHandler");
        // Handle track error

        let autoplay = self.data.get_autoplay(self.guild_id).await;

        tracing::trace!("Autoplay: {}", autoplay);

        let (autopause, _volume) = {
            let settings = self.data.guild_settings_map.read().await.clone();
            let autopause = settings
                .get(&self.guild_id)
                .map(|guild_settings| guild_settings.autopause)
                .unwrap_or_default();
            tracing::trace!("Autopause: {}", autopause);
            let volume = settings
                .get(&self.guild_id)
                .map(|guild_settings| guild_settings.volume)
                .unwrap_or(crate::guild::settings::DEFAULT_VOLUME_LEVEL);
            tracing::trace!("Volume: {}", volume);
            (autopause, volume)
        };

        tracing::trace!("Forgetting skip votes");
        // FIXME
        match self.data.forget_skip_votes(self.guild_id).await {
            Ok(_) => tracing::trace!("Forgot skip votes"),
            Err(e) => tracing::warn!("Error forgetting skip votes: {}", e),
        };

        // Games advance their own rounds and publish their own status.
        let owner = self.data.playback_owner(self.guild_id);
        if owner != PlaybackOwner::Free {
            // A game parked by `/gp end` stayed in the map for exactly this event:
            // `stop()` queues the `End` rather than firing it, so the game has to
            // outlive the command or this handler treats the result as an ordinary
            // track ending and starts autoplay. That `End` is here, so collect it.
            if owner == PlaybackOwner::Game && self.data.gp_remove_if_parked(self.guild_id) {
                tracing::trace!("gp: collected the parked game in {}", self.guild_id);
            }
            return None;
        }

        if autopause {
            tracing::trace!("Pausing");
            // Autopause has no command and no user behind it, but it mutates
            // the queue, so it takes the guard like every other mutation.
            // `Free` is correct: the early return above has already left for
            // any guild a game owns, so by the time control reaches this line
            // nothing holds the lease. Passing `Game` here would be refused for
            // every ordinary guild -- which is to say, always.
            match self
                .data
                .lock_queue(
                    self.guild_id,
                    PlaybackOwner::Free,
                    crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
                )
                .await
            {
                Ok(guard) => {
                    let handler = self.call.lock().await;
                    // Nobody asked for this pause, so a failure has nobody to
                    // report it to.
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "autopause: the bot acting on its own, under its own lease"
                    )]
                    pause_queue(&guard, &handler).ok();
                },
                // A nicety with nobody to answer to: log it and carry on.
                Err(e) => tracing::trace!("autopause skipped in {}: {e}", self.guild_id),
            }
        } else {
            tracing::trace!("Not pausing");
        }

        let music_channel = self.data.get_music_channel(self.guild_id).await;

        // A track that could not play says so, rather than leaving the
        // channel to wonder why the music stopped.
        let failed = track_failed::failures(&tracks).await;
        if !failed.is_empty() {
            if let Some(channel) = self.notice_channel(music_channel).await {
                let transport = DiscordTransport {
                    http: self.http.clone(),
                    cache: self.cache.clone(),
                };
                track_failed::notify(
                    &self.data,
                    &transport,
                    self.guild_id,
                    channel,
                    failed,
                    std::time::Instant::now(),
                )
                .await;
            }
        }

        let mut autoplay = autoplay;

        if autoplay {
            // `debug!` rather than `trace!`: this one is genuinely useful when
            // debugging playback, being the whole track-state slice. It is
            // still not an error.
            tracing::debug!("TrackEvent: {:?}", tracks);
            if get_track_states_union(&tracks).errored {
                self.data.set_autoplay(self.guild_id, false).await;
                tracing::warn!("autoplay disabled for {}: track errored", self.guild_id);
                // Speaks up only when a music channel is configured.
                if let Some(c) = music_channel {
                    self.send_plain(c, AUTOPLAY_STOPPED).await;
                }
                // Carry on without it: the status still says what plays
                // next, or that playback finished.
                autoplay = false;
            }
        }

        let next_exists = self.call.lock().await.queue().current().is_some();
        let game_active = self.data.playback_owner(self.guild_id) != PlaybackOwner::Free;
        match track_end_status(game_active, next_exists, autoplay) {
            TrackEndStatus::Nothing => return None,
            TrackEndStatus::NowPlaying => {
                self.show_now_playing().await;
                return None;
            },
            TrackEndStatus::Finished => {
                self.show_finished().await;
                return None;
            },
            TrackEndStatus::Autoplay => {},
        }

        // The track that just ended seeds the next recommendation. No database:
        // neither YouTube's Mix nor Deezer needs one, so autoplay works without one.
        let ended: Option<TrackHandle> = tracks.first().map(|(_, handle)| (*handle).clone());

        // Where "autoplay off" is announced. The status message resolves its
        // own channel.
        let Some(channel) = self.notice_channel(music_channel).await else {
            // Not connected any more: nowhere to announce, nothing to play into.
            return None;
        };

        // 🔴 This replaces a Spotify path that could never run: it needed client
        // credentials production does not have, and Spotify stopped issuing new
        // Web API apps around 2025-12.
        let Some(next) = self.next_autoplay_track(ended).await else {
            if self.data.playback_owner(self.guild_id) != PlaybackOwner::Free {
                return None;
            }
            // Turning a feature the user switched ON back OFF is not something
            // to do silently: from the channel's point of view the music would
            // simply stop.
            self.data.set_autoplay(self.guild_id, false).await;
            tracing::warn!("autoplay disabled for {}: no recommendation", self.guild_id);
            self.announce_autoplay_off(channel).await;
            self.show_finished_unless_playing().await;
            return None;
        };
        tracing::debug!(
            "autoplay in {}: `{} - {}` from {}",
            self.guild_id,
            next.artist,
            next.title,
            next.source
        );
        let query = autoplay::to_query(&next);

        match queue_query(&self.data, self.guild_id, query, self.call.clone()).await {
            Ok(_) => {
                self.show_now_playing().await;
            },
            Err(CrackedError::GameInProgress) => {},
            Err(e) => {
                self.data.set_autoplay(self.guild_id, false).await;
                tracing::warn!("autoplay disabled for {}: {}", self.guild_id, e);
                self.announce_autoplay_off(channel).await;
                self.show_finished_unless_playing().await;
            },
        }
        None
    }
}

impl TrackEndHandler {
    /// Where a notice goes: the music channel, else the voice channel's chat.
    /// `None` once the bot has left voice.
    ///
    /// 🔑 The Call guard is a temporary, released at the end of the `let`.
    async fn notice_channel(
        &self,
        music_channel: Option<GenericChannelId>,
    ) -> Option<GenericChannelId> {
        if music_channel.is_some() {
            return music_channel;
        }
        let voice = self.call.lock().await.current_channel();
        voice.map(|c| GenericChannelId::new(c.get()))
    }

    /// The status says what is playing now.
    async fn show_now_playing(&self) {
        crate::messaging::status::show_now_playing(
            &self.data,
            self.http.clone(),
            self.cache.clone(),
            self.guild_id,
            &self.call,
        )
        .await;
    }

    /// The status says playback finished.
    async fn show_finished(&self) {
        crate::messaging::status::show_finished(
            &self.data,
            self.http.clone(),
            self.cache.clone(),
            self.guild_id,
        )
        .await;
    }

    /// The status says playback finished -- unless something plays after all.
    /// A recommendation and its queueing take seconds of network time; a
    /// `/play` in that window starts a track and shows it, and a late autoplay
    /// failure must not then call it "Finished" while music plays.
    ///
    /// 🔑 The Call guard is a temporary, released at the end of the `let`,
    /// before `show_finished` takes the slot lock.
    async fn show_finished_unless_playing(&self) {
        let nothing_current = self.call.lock().await.queue().current().is_none();
        if nothing_current {
            self.show_finished().await;
        }
    }

    /// The guild's next recommendation: the front of its buffer, or a refill
    /// seeded from the track that just ended.
    async fn next_autoplay_track(
        &self,
        ended: Option<TrackHandle>,
    ) -> Option<crack_musicreco::Recommendation> {
        let reco = self.data.musicreco.clone()?;
        let guild_id = self.guild_id;
        self.data
            .autoplay_buffer
            .next(guild_id, || async move {
                let Some(ended) = ended else {
                    return Vec::new();
                };
                let meta = match get_track_handle_metadata(&ended).await {
                    Ok(meta) => meta,
                    Err(e) => {
                        tracing::debug!(
                            "autoplay in {guild_id}: no metadata on the ended track: {e}"
                        );
                        return Vec::new();
                    },
                };
                let Some(raw) = autoplay::raw_track(&meta) else {
                    tracing::debug!("autoplay in {guild_id}: the ended track has no title");
                    return Vec::new();
                };
                reco.next_tracks(&raw, autoplay::REFILL_SIZE)
                    .await
                    .unwrap_or_default()
            })
            .await
    }
}

use songbird::input::Input as SongbirdInput;
/// Queues a query and returns the track handle.
///
/// Resolves first, *then* acquires the [`QueueGuard`], the same shape as
/// [`queue_track_back`](crate::music::queue::queue_track_back): resolution is
/// the slow leg (8-15s cold) and `lease.rs` forbids holding exclusion across
/// one, so the guard cannot be supplied by the caller.
///
/// [`PlaybackOwner::Free`] is what it locks as. Its only caller is the autoplay
/// tail of [`TrackEndHandler::act`], which has already returned early for any
/// guild a game owns, so nothing holds the lease by then -- and locking as
/// `Game` would be refused for every ordinary guild.
pub async fn queue_query(
    data: &Data,
    guild_id: GuildId,
    query: QueryType,
    call: Arc<Mutex<Call>>,
) -> Result<TrackHandle, CrackedError> {
    // This is a singleton that holds a reqwest client for the music player.
    let client = crate::http_utils::get_client();
    // This call, this is what does all the work
    // let mut input = query.get_query_source(client.clone());
    // let metadata = input.aux_metadata().await.ok()?;
    // let track = call.as_ref().lock().await.enqueue_input(input).await;
    // add_metadata_to_track(&track, metadata).await;
    let qt = NewQueryType(query);
    let (source, metadata_vec): (SongbirdInput, Vec<NewAuxMetadata>) = qt
        .get_track_source_and_metadata(Some(client.clone()))
        .await?;
    enqueue_resolved_autoplay(data, guild_id, &call, source, metadata_vec).await
}

/// The half of [`queue_query`] after resolution: queue the pick with its track
/// data. Split off so it can be tested without the network.
async fn enqueue_resolved_autoplay(
    data: &Data,
    guild_id: GuildId,
    call: &Arc<Mutex<Call>>,
    source: SongbirdInput,
    metadata_vec: Vec<NewAuxMetadata>,
) -> Result<TrackHandle, CrackedError> {
    let metadata = metadata_vec.into_iter().next().map(|meta| meta.0);
    // Supplied rather than derived: `enqueue_input` would read it back off the
    // input, which for a lazy source means spawning yt-dlp under the guard.
    // Resolution above already produced the duration.
    let preload = preload_from_metadata(metadata.as_ref());
    let guard = data
        .lock_queue(
            guild_id,
            PlaybackOwner::Free,
            crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autoplay),
        )
        .await?;
    // The metadata goes into the track as it is built: see `new_track`.
    Ok(enqueue_input_back(&guard, call, source, metadata, preload).await)
}

/// Event handler to set the volume of the playing track to the volume
/// set in the guild settings after a queue modification.
#[async_trait]
impl EventHandler for ModifyQueueHandler {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        let queue = {
            let handler = self.call.lock().await;
            handler.queue().current_queue()
        };
        let vol = {
            let guild_settings = self.data.get_guild_settings(self.guild_id).await;
            guild_settings.map(|x| x.volume)
        };

        if let (Some(vol), Some(track)) = (vol, queue.first()) {
            // The track can end between the snapshot above and here. That is
            // not worth a panic on songbird's event task.
            let _ = track.set_volume(vol);
        }
        let transport = DiscordTransport {
            http: self.http.clone(),
            cache: self.cache.clone(),
        };
        update_queue_messages(&transport, self.data.clone(), &queue, self.guild_id).await;

        None
    }
}

/// This function goes through all the active "queue" messages that are still
/// being updated and updates them with the current.
pub async fn update_queue_messages(
    transport: &dyn Transport,
    data: Arc<Data>,
    tracks: &[TrackHandle],
    guild_id: GuildId,
) {
    let cache_map = data.guild_cache_map.lock().await.clone();

    let mut messages = match cache_map.get(&guild_id) {
        Some(cache) => cache.queue_messages.clone(),
        None => return,
    };

    for (message, page_lock) in messages.iter_mut() {
        // has the page size shrunk?
        let num_pages = calculate_num_pages(tracks);
        let page = *page_lock.read().await;
        let page_val = usize::min(page, num_pages - 1);
        *page_lock.write().await = page_val;

        let embed = create_queue_embed(tracks, page_val).await;

        let edit_message = courier::edit_rendered_message(
            transport,
            message.channel_id,
            message.id,
            Rendered::card(embed).with_rows(create_nav_btns(page_val, num_pages)),
        )
        .await;

        if edit_message.is_err() {
            forget_queue_message(data.clone(), message, guild_id)
                .await
                .ok();
        };
    }
}

impl TrackEndHandler {
    /// Send a one-line notice to a channel, best effort.
    ///
    /// Failing to deliver an explanation must never be louder than the thing
    /// being explained, so a send error is logged and swallowed (by `post`).
    async fn send_plain(&self, channel: GenericChannelId, content: &str) {
        let transport = DiscordTransport {
            http: self.http.clone(),
            cache: self.cache.clone(),
        };
        courier::post(
            &self.data,
            &transport,
            Destination::Channel(channel),
            &CrackedMessage::Other(content.to_owned()),
            &RenderCx::now(),
        )
        .await;
    }

    /// Tell the channel autoplay has been switched off, in as few words as that
    /// takes. The reason is in the logs.
    async fn announce_autoplay_off(&self, channel: GenericChannelId) {
        self.send_plain(channel, autoplay_off_notice(self.data.musicreco.is_some()))
            .await;
    }
}

/// "Autoplay off" -- unless this deployment has no recommender at all, which is
/// the one reason worth naming.
fn autoplay_off_notice(has_recommender: bool) -> &'static str {
    if has_recommender {
        AUTOPLAY_STOPPED
    } else {
        AUTOPLAY_NEEDS_MUSICRECO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_outcome_from_play_mode() {
        let errored = PlayMode::Errored(songbird::tracks::PlayError::Create(Arc::new(
            songbird::input::AudioStreamError::Unsupported,
        )));
        assert_eq!(end_outcome(&errored), EndOutcome::Errored);
        assert_eq!(end_outcome(&PlayMode::End), EndOutcome::Finished);
        // `TrackQueue::skip` and `/stop` stop the track; that is the only
        // way a track reaches `Stop`.
        assert_eq!(end_outcome(&PlayMode::Stop), EndOutcome::Skipped);
    }

    /// The wording is the user's, exactly, so it is pinned against literals
    /// rather than the constants -- a test comparing a constant to itself
    /// would pass whatever the constant said.
    #[test]
    fn autoplay_off_says_nothing_more_than_it_needs_to() {
        assert_eq!(autoplay_off_notice(true), "Autoplay off");
        assert_eq!(
            autoplay_off_notice(false),
            "Autoplay needs crack-musicreco!"
        );
    }

    /// Autoplay's pick goes into the queue carrying what it resolved to, so
    /// `/queue`, `/nowplaying` and the next refill can read it.
    #[tokio::test]
    async fn an_autoplay_pick_is_queued_with_the_metadata_it_resolved_to() {
        let data = Data(Arc::new(crate::DataInner::default()));
        let guild_id = GuildId::new(1);
        let call = Arc::new(Mutex::new(
            crate::music::ops::test_support::standalone_call(
                guild_id,
                serenity::all::UserId::new(2),
            ),
        ));
        let resolved = vec![NewAuxMetadata(songbird::input::AuxMetadata {
            title: Some("Want You Bad".to_owned()),
            ..Default::default()
        })];

        let track = enqueue_resolved_autoplay(
            &data,
            guild_id,
            &call,
            songbird::input::File::new("/nonexistent/pick.opus").into(),
            resolved,
        )
        .await
        .expect("queued");

        let meta = get_track_handle_metadata(&track).await.expect("metadata");
        assert_eq!(meta.title.as_deref(), Some("Want You Bad"));
    }

    /// A walk-on theme's end never reaches the queue's handling: alone, the
    /// handler does nothing; beside queue tracks, only they go on. Each
    /// theme is forgotten as it is seen.
    #[test]
    fn track_end_ignores_theme_tracks() {
        use crate::economy::registry::EconomyRegistry;
        use uuid::Uuid;
        let reg = EconomyRegistry::default();
        let (theme, other_theme, q1, q2) = (
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            Uuid::from_u128(4),
        );
        reg.add_theme_track(theme);
        reg.add_theme_track(other_theme);
        let id = |u: &Uuid| *u;

        assert_eq!(without_themes(&reg, &[q1], id), Some(vec![q1]));
        assert_eq!(without_themes(&reg, &[] as &[Uuid], id), Some(vec![]));
        assert_eq!(without_themes(&reg, &[theme], id), None, "a theme alone");
        assert!(!reg.is_theme_track(theme), "forgotten once seen");
        assert_eq!(
            without_themes(&reg, &[q1, other_theme, q2], id),
            Some(vec![q1, q2]),
            "mixed: the queue's tracks only"
        );
        assert!(!reg.is_theme_track(other_theme));
    }

    /// Theme and private game clips can end beside queue tracks. Only the
    /// queue track's end should clear the skip votes.
    #[tokio::test]
    async fn out_of_queue_track_ends_leave_the_queue_alone() {
        use serenity::all::UserId;
        use songbird::tracks::TrackState;
        let data = Data(Arc::new(crate::DataInner::default()));
        let guild_id = GuildId::new(1);
        let call = Arc::new(Mutex::new(
            crate::music::ops::test_support::standalone_call(guild_id, UserId::new(2)),
        ));
        let theme_id = uuid::Uuid::from_u128(7);
        data.economy.add_theme_track(theme_id);
        let play = |id: uuid::Uuid| {
            let call = call.clone();
            async move {
                let source = songbird::input::File::new("/nonexistent/clip.opus");
                let mut h = call.lock().await;
                crate::music::queue::play_beside_queue(
                    &mut h,
                    crate::music::queue::new_track(source.into(), None, None),
                    id,
                    1.0,
                )
            }
        };
        let theme = play(theme_id).await;
        let other = play(uuid::Uuid::from_u128(8)).await;
        data.claim_playback(guild_id, PlaybackOwner::FinishLyrics)
            .unwrap();
        let clip = {
            let guard = data
                .lock_queue(
                    guild_id,
                    PlaybackOwner::FinishLyrics,
                    crate::music::audit::Actor::bot(crate::music::audit::BotReason::Game),
                )
                .await
                .unwrap();
            let mut handler = call.lock().await;
            crate::music::queue::play_private_track(
                &guard,
                &mut handler,
                songbird::input::File::new("/nonexistent/private-clip.opus").into(),
                1.0,
            )
        };
        // The driver may deliver its End after the game has closed.
        data.release_playback(guild_id);

        let vote = |data: Data| async move {
            data.guild_cache_map
                .lock()
                .await
                .entry(guild_id)
                .or_default()
                .current_skip_votes
                .insert(UserId::new(5));
        };
        let votes = |data: Data| async move {
            data.guild_cache_map
                .lock()
                .await
                .get(&guild_id)
                .map_or(0, |c| c.current_skip_votes.len())
        };
        vote(data.clone()).await;
        let handler = TrackEndHandler {
            guild_id,
            data: Arc::new(data.clone()),
            cache: Arc::new(Cache::default()),
            http: Arc::new(Http::new(crack_types::get_valid_token())),
            call: call.clone(),
        };
        let state = TrackState::default();

        let ended = handler.act(&EventContext::Track(&[(&state, &theme)])).await;
        assert!(ended.is_none());
        assert_eq!(votes(data.clone()).await, 1, "the theme's end kept them");
        assert!(!data.economy.is_theme_track(theme_id), "forgotten");

        handler.act(&EventContext::Track(&[(&state, &clip)])).await;
        assert_eq!(
            votes(data.clone()).await,
            1,
            "the private clip's end kept them"
        );

        handler
            .act(&EventContext::Track(&[(&state, &clip), (&state, &other)]))
            .await;
        assert_eq!(votes(data.clone()).await, 0);
    }

    /// Every track end decides what the status shows. Until v0.13.0 anything
    /// but autoplay returned before "Now playing" was ever posted.
    #[test]
    fn a_track_ending_decides_what_the_status_shows() {
        use super::{track_end_status, TrackEndStatus::*};

        assert_eq!(track_end_status(true, true, true), Nothing);
        assert_eq!(track_end_status(true, false, false), Nothing);
        assert_eq!(track_end_status(false, true, false), NowPlaying);
        assert_eq!(track_end_status(false, true, true), NowPlaying);
        assert_eq!(track_end_status(false, false, true), Autoplay);
        assert_eq!(track_end_status(false, false, false), Finished);
    }
}
