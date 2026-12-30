use crate::{
    errors::CrackedError,
    guild::operations::GuildSettingsOperations,
    messaging::{
        courier::{self, Destination},
        message::CrackedMessage,
        messages::{AUTOPLAY_NEEDS_MUSICRECO, AUTOPLAY_STOPPED},
        queue_panel,
        render::RenderCx,
        status::DiscordTransport,
        track_failed,
        transport::Transport,
    },
    music::autoplay,
    music::queue::{enqueue_track_back, pause_queue, set_current_volume},
    music::queue_logged::label_of,
    music::PlaybackOwner,
    Data, //, Error,
};
use ::serenity::{
    all::{Cache, GenericChannelId},
    async_trait,
    http::Http,
    model::id::GuildId,
};
use crack_metrics::EndOutcome;
use crack_music::db::track_match::{promptly, TrackMatch};
use crack_music::music::turn::Turn;
use crack_music::music::{
    guild_queue::Owed,
    lookup::Lookup,
    playing::QueueListener,
    resolver::{Job, Kind, RunError},
    view::{EndKind, Left, QueueEntry, Requester, TrackEnded},
};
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
        self.settle_ended(tracks).await;
        let transport = DiscordTransport {
            http: self.http.clone(),
            cache: self.cache.clone(),
        };
        self.after_ended(Arc::new(transport)).await;
    }

    /// The queue's last loading entry was lost after playback stopped into
    /// it: the end of the queue, unless a game owns playback or anything is
    /// queued by now.
    async fn ran_dry(&self) {
        if self.data.playback_owner(self.guild_id) != PlaybackOwner::Free {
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
    /// What every track ending owes whatever else happened, a game included:
    /// the server's saved volume is applied to the queue, and the queue
    /// message is redrawn for the queue as it is now.
    async fn after_ended(&self, transport: Arc<dyn Transport>) {
        if let Some(settings) = self.data.get_guild_settings(self.guild_id).await {
            set_current_volume(&self.data.queue(self.guild_id), settings.volume);
        }
        queue_panel::redraw(&self.data, transport, self.guild_id).await;
    }

    /// Everything a track ending owes besides the queue message: metrics,
    /// autopause, failure notice, and the now-playing status or the end of
    /// the queue.
    async fn settle_ended(&self, tracks: &[TrackEnded]) {
        // A walk-on theme is played beside the queue and never reaches this
        // listener: only the queue's own tracks end here.
        // One that left with its owner's queue was neither skipped nor over.
        for track in tracks.iter().filter(|track| !track.moved) {
            crack_metrics::track_ended(end_outcome(&track.ending.kind));
            if let Some((how, fate)) = track.match_fate() {
                crack_metrics::matched_song_ended(how.via, how.grade, fate);
            }
            if let (Some(url), Some(pool)) = (track.gone(), &self.data.database_pool) {
                promptly(TrackMatch::missed(pool, url)).await;
            }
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

        let autopause = {
            let settings = self.data.guild_settings_map.read().await.clone();
            let autopause = settings
                .get(&self.guild_id)
                .map(|guild_settings| guild_settings.autopause)
                .unwrap_or_default();
            tracing::trace!("Autopause: {}", autopause);
            autopause
        };

        tracing::trace!("Forgetting skip votes");
        // FIXME
        match self.data.forget_skip_votes(self.guild_id).await {
            Ok(_) => tracing::trace!("Forgot skip votes"),
            Err(e) => tracing::warn!("Error forgetting skip votes: {}", e),
        };

        // A voice game owns playback: it advances its own rounds, so no
        // autopause, no autoplay filler and no duplicate now-playing embed
        // while it runs.
        let owner = self.data.playback_owner(self.guild_id);
        if owner != PlaybackOwner::Free {
            // A game parked by `/gp end` stayed in the map for exactly this event:
            // `stop()` queues the `End` rather than firing it, so the game has to
            // outlive the command or this handler treats the result as an ordinary
            // track ending and starts autoplay. That `End` is here, so collect it.
            if owner == PlaybackOwner::Game && self.data.gp_remove_if_parked(self.guild_id) {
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
            self.data.playback_owner(self.guild_id) != PlaybackOwner::Free,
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
            // A game claimed playback during the lookup: autoplay stays on.
            if self.data.playback_owner(self.guild_id) != PlaybackOwner::Free {
                return;
            }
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

        match queue_autoplay_pick(&self.data, self.guild_id, query).await {
            Ok(Some(_)) => {
                self.show_now_playing().await;
            },
            // Stopped, or a game claimed playback, during the lookup: nothing
            // failed, so autoplay's setting is left as it is.
            Ok(None) | Err(CrackedError::GameInProgress) => {},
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

/// Look autoplay's pick up and queue it. `None`: `/stop` or `/leave` ended the
/// lookup, or autoplay is off by now, so nothing is wanted any more.
///
/// The lookup goes through the bot-wide resolver like any other, in the bot's
/// own name. It runs with no lease held (it can take seconds, and `lease.rs`
/// forbids holding exclusion across that); the lease is taken for the queueing.
///
/// [`PlaybackOwner::Free`] is what it locks as. Its only caller is the autoplay
/// tail of [`TrackEndHandler::tracks_ended`], which has already returned early for any
/// guild a game owns, so nothing holds the lease by then -- and locking as
/// `Game` would be refused for every ordinary guild.
async fn queue_autoplay_pick(
    data: &Data,
    guild_id: GuildId,
    query: QueryType,
) -> Result<Option<QueueEntry>, CrackedError> {
    let job = Job {
        guild: guild_id,
        owner: Requester::Auto,
        kind: Kind::Single,
        block: None,
        place: None,
        label: label_of(&query),
    };
    let lookup = Lookup {
        query,
        // The queue ran out: this is what everyone is waiting for.
        starts_now: true,
    };
    let found = match data.resolver.run(job, lookup).await {
        Ok(found) => found,
        Err(RunError::Cancelled) => return Ok(None),
        Err(RunError::Lookup(e)) => return Err(e.into()),
    };
    let guard = data
        .lock_queue(
            guild_id,
            PlaybackOwner::Free,
            crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autoplay),
        )
        .await?;
    // `/stop` turns autoplay off first, and may have come before the lookup
    // did: while the pick itself was being chosen.
    if !data.get_autoplay(guild_id).await {
        return Ok(None);
    }
    Ok(Some(
        enqueue_track_back(&guard, &Turn::house(), found.into_track(None)).await,
    ))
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
    use crack_music::music::lookup::ScriptedBackend;
    use crack_music::music::view::Standing;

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

    /// Data whose lookups `backend` answers, one at a time.
    fn data_over(backend: &Arc<ScriptedBackend>) -> Data {
        let backend: Arc<dyn crack_music::music::lookup::Backend> = backend.clone();
        Data(Arc::new(crate::DataInner {
            resolver: crack_music::music::resolver::Resolver::new(1, backend),
            ..Default::default()
        }))
    }

    /// Autoplay's pick goes into the queue carrying what it resolved to, so
    /// `/queue`, `/nowplaying` and the next refill can read it.
    #[tokio::test]
    async fn an_autoplay_pick_is_looked_up_like_a_play_and_queued_with_what_it_found() {
        let backend = Arc::new(ScriptedBackend::new());
        let data = data_over(&backend);
        let guild_id = GuildId::new(1);
        data.set_autoplay(guild_id, true).await;

        let track = queue_autoplay_pick(
            &data,
            guild_id,
            QueryType::Keywords("Want You Bad".to_owned()),
        )
        .await
        .expect("no error")
        .expect("queued");

        assert_eq!(track.title(), Some("Want You Bad"));
        assert_eq!(track.requester, Some(Requester::Auto));
        assert_eq!(track.standing, Standing::House);
        assert_eq!(data.queue(guild_id).blocks()[0].owner, Requester::Auto);
        assert_eq!(data.queue(guild_id).current().map(|e| e.id), Some(track.id));
        let asked = backend.lookups();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].starts_now, "nothing is playing while it looks");
        let jobs = data.resolver.snapshot().recent;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job.owner, Requester::Auto);
    }

    /// `/stop` while autoplay is still looking its pick up: nothing starts
    /// playing after it.
    #[tokio::test]
    async fn a_stopped_autoplay_lookup_queues_nothing_and_is_no_failure() {
        let backend = Arc::new(ScriptedBackend::new().hanging("pick"));
        let data = data_over(&backend);
        let guild_id = GuildId::new(1);
        data.set_autoplay(guild_id, true).await;
        let stop = async {
            while data.resolver.snapshot().running.is_empty() {
                tokio::task::yield_now().await;
            }
            // As `/stop` does, over a queue that ran out: see `ops::stop`.
            assert_eq!(data.resolver.cancel_guild(guild_id), 1);
        };
        let (picked, ()) = tokio::join!(
            queue_autoplay_pick(&data, guild_id, QueryType::Keywords("pick".to_owned())),
            stop,
        );
        assert!(picked.expect("not an error").is_none());
        assert!(data.queue(guild_id).is_empty());
    }

    /// Whether a searched song looks like the right one is counted as it ends.
    #[test]
    fn a_searched_songs_end_is_counted_by_its_fate() {
        use crack_metrics::{names, testing::capture, MatchGrade, MatchVia};
        use crack_music::music::view::Ending;
        use serenity::all::UserId;
        let asker = UserId::new(7);
        let pick = Some(crack_testing::Matched {
            via: MatchVia::Rusty,
            grade: MatchGrade::Fair,
        });
        let ended = |matched, skipped_by| TrackEnded {
            entry: QueueEntry {
                matched,
                ..QueueEntry::new(uuid::Uuid::new_v4(), None, Some(Requester::User(asker)))
            },
            ending: Ending {
                play_time: std::time::Duration::from_secs(4),
                position: std::time::Duration::from_secs(4),
                kind: EndKind::Stopped,
            },
            left: Left::Nothing,
            skipped_by,
            moved: false,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ((), c) = capture(|| {
            rt.block_on(async {
                let handler = TrackEndHandler {
                    guild_id: GuildId::new(1),
                    data: Arc::new(Data(Arc::new(crate::DataInner::default()))),
                    cache: Arc::new(Cache::default()),
                    http: Arc::new(Http::new(crack_types::get_valid_token())),
                };
                handler
                    .settle_ended(&[
                        ended(pick, Some(asker)),
                        ended(pick, None),
                        ended(None, Some(asker)),
                        // Taken with its owner's queue: counted nowhere.
                        TrackEnded {
                            moved: true,
                            ..ended(pick, None)
                        },
                    ])
                    .await;
            });
        });
        let count = |fate| {
            c.counter(
                names::MATCHED_SONGS,
                &[("via", "rusty"), ("grade", "fair"), ("fate", fate)],
            )
        };
        assert_eq!(count("quick_skip"), Some(1));
        assert_eq!(count("kept"), Some(1));
        assert_eq!(
            c.counter(names::TRACKS_ENDED, &[("outcome", "skipped")]),
            Some(3)
        );
    }

    /// `/stop` while the pick was still being chosen: there was no lookup to end.
    #[tokio::test]
    async fn a_pick_is_not_queued_once_autoplay_is_off() {
        let backend = Arc::new(ScriptedBackend::new());
        let data = data_over(&backend);
        let guild_id = GuildId::new(1);
        data.set_autoplay(guild_id, false).await;
        let picked =
            queue_autoplay_pick(&data, guild_id, QueryType::Keywords("pick".to_owned())).await;
        assert!(picked.expect("not an error").is_none());
        assert!(data.queue(guild_id).is_empty());
    }

    #[tokio::test]
    async fn an_autoplay_pick_that_is_not_found_is_an_error() {
        let backend = Arc::new(ScriptedBackend::new().failing("pick"));
        let data = data_over(&backend);
        let picked = queue_autoplay_pick(
            &data,
            GuildId::new(1),
            QueryType::Keywords("pick".to_owned()),
        )
        .await;
        assert!(picked.is_err());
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

    /// A track ending applies the server's saved volume and redraws the
    /// tracked queue message, in every server.
    #[tokio::test]
    async fn a_track_ending_applies_the_saved_volume_and_redraws_the_queue_message() {
        use crate::messaging::panel::Tracked;
        use crate::messaging::test_support::{FakeTransport, Op};
        use crate::music::ops::test_support::{fake_player, queue_on, GUILD};
        use crack_music::music::player::FakeCall;

        let data = Data(Arc::new(crate::DataInner::default()));
        let music = data.music_data();
        queue_on(&music, 2).await;
        let mut settings = crate::guild::settings::GuildSettings::new(
            crack_types::discord::ToRef::to_ref(&GUILD),
            None,
            None,
        );
        settings.volume = 0.25;
        data.set_guild_settings(GUILD, settings).await;
        {
            let slot = data.queue_panel(GUILD);
            slot.lock().await.message = Some(Tracked {
                channel: serenity::all::GenericChannelId::new(5),
                id: serenity::all::MessageId::new(100),
            });
        }
        let handler = TrackEndHandler {
            guild_id: GUILD,
            data: Arc::new(data.clone()),
            cache: Arc::new(Cache::default()),
            http: Arc::new(Http::new(crack_types::get_valid_token())),
        };
        let fake = Arc::new(FakeTransport::default());
        handler.after_ended(fake.clone()).await;
        queue_panel::wait_idle(&data, GUILD).await;
        data.queue(GUILD).settled().await;

        assert!(
            fake.ops().iter().any(|op| matches!(op, Op::Edit(5, 100))),
            "{:?}",
            fake.ops()
        );
        assert!(fake_player(&music)
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Volume(v) if (*v - 0.25).abs() < f32::EPSILON)));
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
