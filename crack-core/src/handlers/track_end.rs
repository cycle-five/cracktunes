use crate::{
    commands::music::queue::{keep_clamped_page, render_queue_message},
    errors::CrackedError,
    guild::operations::GuildSettingsOperations,
    messaging::{
        courier::{self, Destination},
        message::CrackedMessage,
        messages::{AUTOPLAY_NEEDS_MUSICRECO, AUTOPLAY_STOPPED},
        render::RenderCx,
        status::DiscordTransport,
        track_failed,
        transport::Transport,
    },
    music::autoplay,
    music::query::NewQueryType,
    music::queue::{enqueue_input_back, pause_queue, preload_from_metadata, set_current_volume},
    music::PlaybackOwner,
    utils::forget_queue_message,
    Data, //, Error,
};
use ::serenity::{
    all::{Cache, GenericChannelId},
    async_trait,
    http::Http,
    model::id::GuildId,
};
use crack_metrics::EndOutcome;
use crack_music::music::{
    guild_queue::Owed,
    player::PlaySource,
    playing::QueueListener,
    view::{EndKind, Left, QueueEntry, TrackEnded},
};
use crack_types::NewAuxMetadata;
use crack_types::QueryType;
use std::sync::Arc;

/// Handler for the end of a track event.
// This needs enough context to be able to send messages to the appropriate
// channels for the music player.
pub struct TrackEndHandler {
    pub guild_id: GuildId,
    pub data: Arc<Data>,
    pub cache: Arc<Cache>,
    pub http: Arc<Http>,
}

// use crate::commands::play_utils::queue_track_ready_front;
// use crate::commands::play_utils::ready_query2;
pub struct ModifyQueueHandler {
    pub guild_id: GuildId,
    pub data: Arc<Data>,
    pub http: Arc<Http>,
    pub cache: Arc<Cache>,
}

/// How a queue track ended, for the playback metrics.
///
/// A skip or stop ends the track as [`EndKind::Stopped`] (songbird's
/// `TrackQueue::skip` calls `stop_current`); a natural end is `Finished`.
fn end_outcome(kind: &EndKind) -> EndOutcome {
    match kind {
        EndKind::Failed { .. } => EndOutcome::Errored,
        EndKind::Stopped => EndOutcome::Skipped,
        EndKind::Finished => EndOutcome::Finished,
    }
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
    /// A `/gp` game owns playback.
    Nothing,
    /// The next track is still being resolved: it is neither announced nor
    /// the end of the queue. The queue announces the end if the load is lost.
    Waiting,
    /// The end recorded an empty queue, but entries have arrived since: ask
    /// the queue ([`GuildQueue::owe_end`](crack_music::music::guild_queue::GuildQueue::owe_end)).
    Owe,
}

/// What the live queue holds now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    Empty,
    /// Only loading entries.
    Loading,
    /// A ready entry is current.
    Ready,
}

/// Decide [`TrackEndStatus`] from the facts that matter: `left` is what the
/// queue held when the last track's end was recorded, `live` what it holds now.
pub fn track_end_status(gp_active: bool, left: Left, live: Live, autoplay: bool) -> TrackEndStatus {
    if gp_active {
        return TrackEndStatus::Nothing;
    }
    match (left, live) {
        (Left::Ready | Left::Loading, Live::Ready) => TrackEndStatus::NowPlaying,
        // 🪤 A ready track that has left the front by now (skipped, removed
        // or failed into a loading entry) is no card to show: its own end
        // is still to come and decides.
        (Left::Ready | Left::Loading | Left::Departing, _) => TrackEndStatus::Waiting,
        (Left::Nothing, Live::Empty) => queue_ended(autoplay),
        (Left::Nothing, _) => TrackEndStatus::Owe,
    }
}

/// The status after [`GuildQueue::owe_end`](crack_music::music::guild_queue::GuildQueue::owe_end)
/// answered for an end that recorded an empty queue.
fn owed_status(owed: Owed, autoplay: bool) -> TrackEndStatus {
    match owed {
        Owed::Marked => TrackEndStatus::Waiting,
        Owed::Playing => TrackEndStatus::NowPlaying,
        Owed::Empty => queue_ended(autoplay),
    }
}

/// What a lost loading entry (`RanDry`) comes to: the end of the queue only
/// if nothing is queued by now. `owed` is what `owe_end` answered.
fn ran_dry_status(gp_active: bool, owed: Owed, autoplay: bool) -> TrackEndStatus {
    if gp_active {
        return TrackEndStatus::Nothing;
    }
    match owed {
        Owed::Marked | Owed::Playing => TrackEndStatus::Waiting,
        Owed::Empty => queue_ended(autoplay),
    }
}

/// The status of a queue that ran out.
fn queue_ended(autoplay: bool) -> TrackEndStatus {
    if autoplay {
        TrackEndStatus::Autoplay
    } else {
        TrackEndStatus::Finished
    }
}

/// What `queue` holds now.
fn live_of(queue: &crack_music::music::guild_queue::GuildQueue) -> Live {
    match queue.current() {
        None => Live::Empty,
        Some(e) if e.pending => Live::Loading,
        Some(_) => Live::Ready,
    }
}

/// Handle the end of a track.
#[async_trait]
impl QueueListener for TrackEndHandler {
    async fn tracks_ended(&self, tracks: &[TrackEnded]) {
        // A walk-on theme is played beside the queue and never reaches this
        // listener: only the queue's own tracks end here.
        for track in tracks {
            crack_metrics::track_ended(end_outcome(&track.ending.kind));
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

        // A guilty pleasure game owns playback: its per-track handler advances
        // the rounds, so no autopause, no autoplay filler and no duplicate
        // now-playing embed while it runs.
        if self.data.gp_is_active(self.guild_id) {
            // A game parked by `/gp end` stayed in the map for exactly this event:
            // `stop()` queues the `End` rather than firing it, so the game has to
            // outlive the command or this handler treats the result as an ordinary
            // track ending and starts autoplay. That `End` is here, so collect it.
            if self.data.gp_remove_if_parked(self.guild_id) {
                tracing::trace!("gp: collected the parked game in {}", self.guild_id);
            }
            return;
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
                    // Nobody asked for this pause, so a failure has nobody to
                    // report it to.
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "autopause: the bot acting on its own, under its own lease"
                    )]
                    pause_queue(&guard).await.ok();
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
        let failed = track_failed::failures(tracks);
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
            tracing::debug!("tracks ended: {:?}", tracks);
            if tracks
                .iter()
                .any(|t| matches!(t.ending.kind, EndKind::Failed { .. }))
            {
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

        let queue = self.data.queue(self.guild_id);
        let left = tracks.last().map_or(Left::Nothing, |t| t.left);
        let status = track_end_status(
            self.data.gp_is_active(self.guild_id),
            left,
            live_of(&queue),
            autoplay,
        );
        // The track that just ended seeds the next recommendation.
        let ended: Option<QueueEntry> = tracks.first().map(|t| t.entry.clone());
        let status = match status {
            TrackEndStatus::Owe => owed_status(queue.owe_end(), autoplay),
            other => other,
        };
        match status {
            TrackEndStatus::Nothing | TrackEndStatus::Waiting | TrackEndStatus::Owe => {},
            TrackEndStatus::NowPlaying => self.show_now_playing().await,
            TrackEndStatus::Finished | TrackEndStatus::Autoplay => {
                self.end_of_queue(status, music_channel, ended).await;
            },
        }
    }

    /// The queue's last loading entry was lost after playback stopped into
    /// it: the end of the queue, unless a game owns playback or anything is
    /// queued by now.
    async fn ran_dry(&self) {
        if self.data.gp_is_active(self.guild_id) {
            return;
        }
        let queue = self.data.queue(self.guild_id);
        let autoplay = self.data.get_autoplay(self.guild_id).await;
        // Check and mark in one step: entries queued since are owed the end.
        let status = ran_dry_status(false, queue.owe_end(), autoplay);
        if matches!(status, TrackEndStatus::Finished | TrackEndStatus::Autoplay) {
            let music_channel = self.data.get_music_channel(self.guild_id).await;
            self.end_of_queue(status, music_channel, queue.last_played())
                .await;
        }
    }
}

impl TrackEndHandler {
    /// The queue ran out of tracks: say it finished, or ask autoplay for the
    /// next one. `status` is `Finished` or `Autoplay`; `ended` seeds the
    /// recommendation. Shared by a track ending on an empty queue and by a
    /// loading entry that was lost ([`QueueListener::ran_dry`]).
    async fn end_of_queue(
        &self,
        status: TrackEndStatus,
        music_channel: Option<GenericChannelId>,
        ended: Option<QueueEntry>,
    ) {
        if status == TrackEndStatus::Finished {
            self.show_finished().await;
            return;
        }
        // Where "autoplay off" is announced. The status message resolves its
        // own channel.
        let Some(channel) = self.notice_channel(music_channel).await else {
            // Not connected any more: nowhere to announce, nothing to play into.
            return;
        };

        // 🔴 This replaces a Spotify path that could never run: it needed client
        // credentials production does not have, and Spotify stopped issuing new
        // Web API apps around 2025-12.
        let Some(next) = self.next_autoplay_track(ended).await else {
            // Turning a feature the user switched ON back OFF is not something
            // to do silently: from the channel's point of view the music would
            // simply stop.
            self.data.set_autoplay(self.guild_id, false).await;
            tracing::warn!("autoplay disabled for {}: no recommendation", self.guild_id);
            self.announce_autoplay_off(channel).await;
            self.show_finished_unless_playing().await;
            return;
        };
        tracing::debug!(
            "autoplay in {}: `{} - {}` from {}",
            self.guild_id,
            next.artist,
            next.title,
            next.source
        );
        let query = autoplay::to_query(&next);

        match queue_query(&self.data, self.guild_id, query).await {
            Ok(_) => {
                self.show_now_playing().await;
            },
            Err(e) => {
                self.data.set_autoplay(self.guild_id, false).await;
                tracing::warn!("autoplay disabled for {}: {}", self.guild_id, e);
                self.announce_autoplay_off(channel).await;
                self.show_finished_unless_playing().await;
            },
        }
    }

    /// Where a notice goes: the music channel, else the voice channel's chat.
    /// `None` once the bot has left voice.
    ///
    async fn notice_channel(
        &self,
        music_channel: Option<GenericChannelId>,
    ) -> Option<GenericChannelId> {
        if music_channel.is_some() {
            return music_channel;
        }
        let voice = self.data.voices.of(self.guild_id).channel().await;
        voice.map(|c| GenericChannelId::new(c.get()))
    }

    /// The status says what is playing now.
    async fn show_now_playing(&self) {
        crate::messaging::status::show_now_playing(
            &self.data,
            self.http.clone(),
            self.cache.clone(),
            self.guild_id,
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
    async fn show_finished_unless_playing(&self) {
        let nothing_current = !self.data.queue(self.guild_id).has_current();
        if nothing_current {
            self.show_finished().await;
        }
    }

    /// The guild's next recommendation: the front of its buffer, or a refill
    /// seeded from the track that just ended.
    async fn next_autoplay_track(
        &self,
        ended: Option<QueueEntry>,
    ) -> Option<crack_musicreco::Recommendation> {
        let reco = self.data.musicreco.clone()?;
        let guild_id = self.guild_id;
        self.data
            .autoplay_buffer
            .next(guild_id, || async move {
                let Some(ended) = ended else {
                    return Vec::new();
                };
                let Some(meta) = ended.meta else {
                    tracing::debug!("autoplay in {guild_id}: no metadata on the ended track");
                    return Vec::new();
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

/// Queues a query and returns the track handle.
///
/// Resolves first, *then* acquires the [`QueueGuard`], the same shape as
/// [`queue_track_back`](crate::music::queue::queue_track_back): resolution is
/// the slow leg (8-15s cold) and `lease.rs` forbids holding exclusion across
/// one, so the guard cannot be supplied by the caller.
///
/// [`PlaybackOwner::Free`] is what it locks as. Its only caller is the autoplay
/// tail of [`TrackEndHandler::tracks_ended`], which has already returned early for any
/// guild a game owns, so nothing holds the lease by then -- and locking as
/// `Game` would be refused for every ordinary guild.
pub async fn queue_query(
    data: &Data,
    guild_id: GuildId,
    query: QueryType,
) -> Result<QueueEntry, CrackedError> {
    // This is a singleton that holds a reqwest client for the music player.
    let client = crate::http_utils::get_client();
    // This call, this is what does all the work
    // let mut input = query.get_query_source(client.clone());
    // let metadata = input.aux_metadata().await.ok()?;
    // let track = call.as_ref().lock().await.enqueue_input(input).await;
    // add_metadata_to_track(&track, metadata).await;
    let qt = NewQueryType(query);
    let (source, metadata_vec): (PlaySource, Vec<NewAuxMetadata>) = qt
        .get_track_source_and_metadata(Some(client.clone()))
        .await?;
    enqueue_resolved_autoplay(data, guild_id, source, metadata_vec).await
}

/// The half of [`queue_query`] after resolution: queue the pick with its track
/// data. Split off so it can be tested without the network.
async fn enqueue_resolved_autoplay(
    data: &Data,
    guild_id: GuildId,
    source: PlaySource,
    metadata_vec: Vec<NewAuxMetadata>,
) -> Result<QueueEntry, CrackedError> {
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
    Ok(enqueue_input_back(&guard, source, metadata, preload).await)
}

/// Set the volume of the playing track to the volume set in the guild
/// settings after a queue modification, and refresh the queue messages.
#[async_trait]
impl QueueListener for ModifyQueueHandler {
    async fn tracks_ended(&self, _ended: &[TrackEnded]) {
        let vol = {
            let guild_settings = self.data.get_guild_settings(self.guild_id).await;
            guild_settings.map(|x| x.volume)
        };

        if let Some(vol) = vol {
            set_current_volume(&self.data.queue(self.guild_id), vol);
        }
        let transport = DiscordTransport {
            http: self.http.clone(),
            cache: self.cache.clone(),
        };
        let entries = self.data.queue(self.guild_id).entries();
        update_queue_messages(&transport, self.data.clone(), &entries, self.guild_id).await;
    }
}

/// This function goes through all the active "queue" messages that are still
/// being updated and updates them with the current.
pub async fn update_queue_messages(
    transport: &dyn Transport,
    data: Arc<Data>,
    tracks: &[QueueEntry],
    guild_id: GuildId,
) {
    let cache_map = data.guild_cache_map.lock().await.clone();

    let mut messages = match cache_map.get(&guild_id) {
        Some(cache) => cache.queue_messages.clone(),
        None => return,
    };

    for (message, state_lock) in messages.iter_mut() {
        // Each message in its own form. A press can change the state while
        // the render or the edit is in flight, so look again afterwards and
        // redraw from the new state if it did; the lock is never held across
        // either.
        let mut failed = false;
        for _ in 0..REDRAW_ATTEMPTS {
            let wanted = *state_lock.read().await;
            let (rendered, drawn) = render_queue_message(&data, guild_id, tracks, wanted).await;
            // The queue may have shrunk under the page: keep the clamp, but
            // only on the state it was drawn from. A press that landed since
            // owns the state, and is drawn on the next try.
            keep_clamped_page(state_lock, wanted, drawn).await;

            let edited =
                courier::edit_rendered_message(transport, message.channel_id, message.id, rendered)
                    .await;
            if edited.is_err() {
                failed = true;
                break;
            }
            if *state_lock.read().await == drawn {
                break;
            }
        }

        if failed {
            forget_queue_message(data.clone(), message, guild_id)
                .await
                .ok();
        }
    }
}

/// How often one redraw draws a message again because a button press changed
/// its form while the edit was in flight.
const REDRAW_ATTEMPTS: usize = 3;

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
    fn end_outcome_from_end_kind() {
        let failed = EndKind::Failed {
            reason: crack_common::failure::FailReason::Format,
            error: "unsupported".to_owned(),
        };
        assert_eq!(end_outcome(&failed), EndOutcome::Errored);
        assert_eq!(end_outcome(&EndKind::Finished), EndOutcome::Finished);
        // `TrackQueue::skip` and `/stop` stop the track; that is the only
        // way a track reaches `Stopped`.
        assert_eq!(end_outcome(&EndKind::Stopped), EndOutcome::Skipped);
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
        let resolved = vec![NewAuxMetadata(songbird::input::AuxMetadata {
            title: Some("Want You Bad".to_owned()),
            ..Default::default()
        })];

        let track = enqueue_resolved_autoplay(
            &data,
            guild_id,
            PlaySource::url("https://example.invalid/pick"),
            resolved,
        )
        .await
        .expect("queued");

        assert_eq!(track.title(), Some("Want You Bad"));
    }

    /// A track that ends in the queue reaches the handler by way of the
    /// queue's own listener: the skip votes are forgotten, and the next
    /// track is the queue's current one.
    #[tokio::test]
    async fn an_ended_track_reaches_the_handler_through_the_queue() {
        use crate::music::ops::test_support::{fake_player, queue_on, GUILD};
        use serenity::all::UserId;
        let data = Data(Arc::new(crate::DataInner::default()));
        let music = data.music_data();
        let ids = queue_on(&music, 2).await;
        let queue = data.queue(GUILD);
        queue.add_listener(Arc::new(TrackEndHandler {
            guild_id: GUILD,
            data: Arc::new(data.clone()),
            cache: Arc::new(Cache::default()),
            http: Arc::new(Http::new(crack_types::get_valid_token())),
        }));
        data.guild_cache_map
            .lock()
            .await
            .entry(GUILD)
            .or_default()
            .current_skip_votes
            .insert(UserId::new(5));
        queue.settled().await;

        fake_player(&music).finish(ids[0], std::time::Duration::from_secs(1));
        queue.settled().await;

        let votes = data
            .guild_cache_map
            .lock()
            .await
            .get(&GUILD)
            .map_or(0, |c| c.current_skip_votes.len());
        assert_eq!(votes, 0, "the end forgot the skip votes");
        assert_eq!(
            queue.current().map(|e| e.id),
            Some(ids[1]),
            "the second track is current"
        );
    }

    /// A redraw draws each tracked message in the form that message is in.
    #[tokio::test]
    async fn a_redraw_keeps_each_message_in_its_own_form() {
        use crate::messaging::test_support::FakeTransport;
        use crate::music::ops::test_support::{queue_on, GUILD};
        use crack_guild::cache::QueueMessageState;
        use crack_model::Row;
        use crack_types::QueueForm;
        use serenity::all::Message;
        use tokio::sync::RwLock;

        let data = Data(Arc::new(crate::DataInner::default()));
        queue_on(&data.music_data(), 3).await;
        let tracked = |id: u64, form: QueueForm| {
            let mut message = Message::default();
            message.id = serenity::all::MessageId::new(id);
            (
                message,
                Arc::new(RwLock::new(QueueMessageState { page: 0, form })),
            )
        };
        data.guild_cache_map
            .lock()
            .await
            .entry(GUILD)
            .or_default()
            .queue_messages = vec![
            tracked(11, QueueForm::Full),
            tracked(12, QueueForm::Collapsed),
        ];

        let transport = FakeTransport::default();
        let entries = data.queue(GUILD).entries();
        update_queue_messages(&transport, Arc::new(data.clone()), &entries, GUILD).await;

        let ids = |r: &crate::messaging::render::Rendered| -> Vec<String> {
            r.rows
                .iter()
                .flat_map(|row| match row {
                    Row::Buttons(b) => b.iter().map(|b| b.id.clone()).collect(),
                    _ => Vec::new(),
                })
                .collect()
        };
        let sent = transport.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            ids(&sent[0]),
            ["q:first", "q:prev:0", "q:next:1", "q:last", "q:collapse:0"]
        );
        assert_eq!(ids(&sent[1]), ["q:expand:0"]);
    }

    /// A transport that runs `press` once, during the first edit: a button
    /// press landing while a redraw is in flight.
    struct PressDuringEdit {
        inner: crate::messaging::test_support::FakeTransport,
        press: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    #[serenity::async_trait]
    impl Transport for PressDuringEdit {
        async fn send(
            &self,
            channel: serenity::all::GenericChannelId,
            out: crate::messaging::render::Rendered,
        ) -> Result<serenity::all::MessageId, crate::messaging::transport::TransportError> {
            self.inner.send(channel, out).await
        }
        async fn edit(
            &self,
            channel: serenity::all::GenericChannelId,
            id: serenity::all::MessageId,
            out: crate::messaging::render::Rendered,
        ) -> Result<(), crate::messaging::transport::TransportError> {
            let press = self.press.lock().unwrap().take();
            if let Some(press) = press {
                press();
            }
            self.inner.edit(channel, id, out).await
        }
        async fn delete(
            &self,
            channel: serenity::all::GenericChannelId,
            id: serenity::all::MessageId,
        ) -> Result<(), crate::messaging::transport::TransportError> {
            self.inner.delete(channel, id).await
        }
        async fn clear_components(
            &self,
            channel: serenity::all::GenericChannelId,
            id: serenity::all::MessageId,
        ) -> Result<(), crate::messaging::transport::TransportError> {
            self.inner.clear_components(channel, id).await
        }
        fn last_message_id(
            &self,
            guild: GuildId,
            channel: serenity::all::GenericChannelId,
        ) -> Option<serenity::all::MessageId> {
            self.inner.last_message_id(guild, channel)
        }
    }

    /// One tracked message over a 45-track queue (two pages), in `start`;
    /// a redraw during which `press` changes its state. Returns the final
    /// state and the footer text of each edit sent.
    async fn redraw_with_press(
        start: crack_guild::cache::QueueMessageState,
        press: impl FnOnce(&mut crack_guild::cache::QueueMessageState) + Send + 'static,
    ) -> (crack_guild::cache::QueueMessageState, Vec<Vec<String>>) {
        use crate::music::ops::test_support::{queue_on, GUILD};
        use crack_model::Row;
        use serenity::all::Message;
        use tokio::sync::RwLock;

        let data = Data(Arc::new(crate::DataInner::default()));
        queue_on(&data.music_data(), 45).await;
        let mut message = Message::default();
        message.id = serenity::all::MessageId::new(11);
        let state = Arc::new(RwLock::new(start));
        data.guild_cache_map
            .lock()
            .await
            .entry(GUILD)
            .or_default()
            .queue_messages = vec![(message, state.clone())];

        let hook_state = state.clone();
        let transport = PressDuringEdit {
            inner: crate::messaging::test_support::FakeTransport::default(),
            press: std::sync::Mutex::new(Some(Box::new(move || {
                press(&mut hook_state.try_write().unwrap());
            }))),
        };
        let entries = data.queue(GUILD).entries();
        update_queue_messages(&transport, Arc::new(data.clone()), &entries, GUILD).await;

        let sent = transport.inner.sent.lock().unwrap();
        let ids = sent
            .iter()
            .map(|r| {
                r.rows
                    .iter()
                    .flat_map(|row| match row {
                        Row::Buttons(b) => b.iter().map(|b| b.id.clone()).collect(),
                        _ => Vec::new(),
                    })
                    .collect()
            })
            .collect();
        let end = *state.try_read().unwrap();
        (end, ids)
    }

    /// A paging press landing during the redraw is kept, and drawn.
    #[tokio::test]
    async fn a_page_pressed_during_a_redraw_is_not_written_back() {
        use crack_guild::cache::QueueMessageState;
        use crack_types::QueueForm;
        let (end, edits) = redraw_with_press(
            QueueMessageState {
                page: 0,
                form: QueueForm::Full,
            },
            |state| state.page = 1,
        )
        .await;
        assert_eq!(end.page, 1, "the press's page survives the redraw");
        // Drawn from the old state, then again from the pressed one.
        assert_eq!(edits.len(), 2);
    }

    /// A form press landing during the redraw is drawn on the next try.
    #[tokio::test]
    async fn a_form_pressed_during_a_redraw_is_drawn_next() {
        use crack_guild::cache::QueueMessageState;
        use crack_types::QueueForm;
        let (end, edits) = redraw_with_press(
            QueueMessageState {
                page: 0,
                form: QueueForm::Full,
            },
            |state| state.form = QueueForm::Collapsed,
        )
        .await;
        assert_eq!(end.form, QueueForm::Collapsed);
        assert_eq!(edits.len(), 2);
        assert_eq!(
            edits[0],
            ["q:first", "q:prev:0", "q:next:1", "q:last", "q:collapse:0"]
        );
        assert_eq!(edits[1], ["q:expand:0"]);
    }

    fn entries_of_45() -> Vec<crack_music::music::view::QueueEntry> {
        (0..45)
            .map(|_| crack_music::music::view::QueueEntry::new(uuid::Uuid::new_v4(), None, None))
            .collect()
    }

    /// With no press, one edit.
    #[tokio::test]
    async fn a_redraw_with_no_press_edits_once_and_clamps_the_page() {
        use crack_guild::cache::QueueMessageState;
        use crack_types::QueueForm;
        let (end, edits) = redraw_with_press(
            QueueMessageState {
                page: 9,
                form: QueueForm::Full,
            },
            |_| {},
        )
        .await;
        // The press hook ran (a no-op) during the first edit, so the state is
        // unchanged from what was drawn: one edit.
        assert_eq!(
            end.page,
            crate::utils::calculate_num_pages(&entries_of_45()) - 1
        );
        assert_eq!(edits.len(), 1);
    }

    /// What `owe_end` and `ran_dry` decide, without Discord.
    #[test]
    fn the_owed_end_decides_without_a_live_check() {
        use super::{owed_status, ran_dry_status, TrackEndStatus::*};
        use crack_music::music::guild_queue::Owed;

        assert_eq!(owed_status(Owed::Marked, true), Waiting);
        assert_eq!(owed_status(Owed::Playing, false), NowPlaying);
        assert_eq!(owed_status(Owed::Empty, true), Autoplay);
        assert_eq!(owed_status(Owed::Empty, false), Finished);
        // A lost load ends the queue only when nothing is queued by now.
        assert_eq!(ran_dry_status(false, Owed::Empty, false), Finished);
        assert_eq!(ran_dry_status(false, Owed::Empty, true), Autoplay);
        assert_eq!(ran_dry_status(false, Owed::Marked, false), Waiting);
        assert_eq!(ran_dry_status(false, Owed::Playing, true), Waiting);
        // A game owns playback whatever the queue holds.
        for owed in [Owed::Marked, Owed::Playing, Owed::Empty] {
            assert_eq!(ran_dry_status(true, owed, true), Nothing);
        }
    }

    /// Every row of what a track's end decides.
    #[test]
    fn a_track_ending_decides_what_the_status_shows() {
        use super::{track_end_status, Live, TrackEndStatus::*};
        use crack_music::music::view::Left;

        // A game owns playback before anything else.
        for left in [Left::Nothing, Left::Departing, Left::Loading, Left::Ready] {
            for live in [Live::Empty, Live::Loading, Live::Ready] {
                assert_eq!(track_end_status(true, left, live, true), Nothing);
            }
        }
        // A ready current at the end: now playing.
        assert_eq!(
            track_end_status(false, Left::Ready, Live::Ready, false),
            NowPlaying
        );
        // The ready track left the front before the handler ran: wait for
        // its own end rather than show a loading entry as a card.
        for live in [Live::Empty, Live::Loading] {
            assert_eq!(track_end_status(false, Left::Ready, live, false), Waiting);
        }
        // Only loading entries at the end: wait, or play what became ready;
        // never end the queue here.
        assert_eq!(
            track_end_status(false, Left::Loading, Live::Loading, true),
            Waiting
        );
        assert_eq!(
            track_end_status(false, Left::Loading, Live::Empty, true),
            Waiting
        );
        assert_eq!(
            track_end_status(false, Left::Loading, Live::Ready, false),
            NowPlaying
        );
        // Another stopped track's end is due: it decides, never this one.
        for live in [Live::Empty, Live::Loading, Live::Ready] {
            assert_eq!(
                track_end_status(false, Left::Departing, live, true),
                Waiting
            );
        }
        // Nothing at the end: an empty queue ends; otherwise ask the queue.
        assert_eq!(
            track_end_status(false, Left::Nothing, Live::Empty, true),
            Autoplay
        );
        assert_eq!(
            track_end_status(false, Left::Nothing, Live::Empty, false),
            Finished
        );
        assert_eq!(
            track_end_status(false, Left::Nothing, Live::Loading, false),
            Owe
        );
        assert_eq!(
            track_end_status(false, Left::Nothing, Live::Ready, true),
            Owe
        );
    }
}
