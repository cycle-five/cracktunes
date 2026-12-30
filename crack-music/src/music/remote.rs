//! Queue operations for callers with no poise `Context` -- the web dashboard and the now-playing buttons.
//!
//! Everything that touches the queue or songbird for the dashboard lives here,
//! inside crack-music, so it stays behind the workspace `clippy.toml`'s bans
//! (no `Songbird::get`). crack-web only sees the plain types below.

use crate::music::{
    audit::Actor,
    guild_queue::GuildQueue,
    ops,
    view::{Playback, QueueEntry},
    voice::VoiceState,
    MusicData, PlaybackOwner, QueueGuard,
};
use crack_common::cards::{EchoLine, Via};
use crack_common::message::CrackedMessage;
use crack_common::messages::{queue_made_room, uploads_stayed};
use crack_common::render::RenderCx;
use crack_common::transport::DiscordTransport;
use serenity::all::{Cache, ChannelId, GuildId, Http, UserId};
use std::{future::Future, sync::Arc, time::Duration};
use uuid::Uuid;

pub use crate::music::view::Requester;

/// One queued track, as the dashboard shows it.
#[derive(Debug, Clone)]
pub struct TrackSummary {
    pub id: Uuid,
    pub title: Option<String>,
    /// The artist or uploader, as the track's metadata names it.
    pub artist: Option<String>,
    pub url: Option<String>,
    pub duration: Option<Duration>,
    pub requester: Option<Requester>,
    /// A place held for a track still being resolved: no length yet.
    pub pending: bool,
}

/// A guild's queue, as the dashboard may show it.
#[derive(Debug, Clone)]
pub enum QueueState {
    /// Not connected, or nothing queued.
    Idle,
    /// A `/gp` game owns playback: the queue would give the answers away.
    Hidden,
    /// `tracks[0]` is playing; `bot_channel` is where.
    Playing {
        bot_channel: ChannelId,
        tracks: Vec<TrackSummary>,
        /// `tracks[0]` is paused.
        paused: bool,
        /// `tracks[0]` repeats forever.
        looping: bool,
    },
}

/// The queue in `guild_id`. A game hides it before the call is even looked up.
pub async fn queue_state(data: &MusicData, guild_id: GuildId) -> QueueState {
    unless_a_game(data, guild_id, async {
        match data.voices.of(guild_id).channel().await {
            Some(_) => state_of_queue(&data.queues.get(guild_id)).await,
            None => QueueState::Idle,
        }
    })
    .await
}

/// `read`, unless a game owns playback before it starts or by the time it
/// ends: a game that claims and enqueues mid-read must not have its first
/// title published.
async fn unless_a_game(
    data: &MusicData,
    guild_id: GuildId,
    read: impl Future<Output = QueueState>,
) -> QueueState {
    if data.playback_owner(guild_id) != PlaybackOwner::Free {
        return QueueState::Hidden;
    }
    let state = read.await;
    if data.playback_owner(guild_id) != PlaybackOwner::Free {
        return QueueState::Hidden;
    }
    state
}

/// A guild's queue, as the dashboard may show it.
pub(crate) async fn state_of_queue(queue: &GuildQueue) -> QueueState {
    let (view, info) = queue.view_and_playback().await;
    match view.channel {
        Some(bot_channel) if !view.is_empty() => {
            let (paused, looping) = flags_of_playback(info.as_ref());
            QueueState::Playing {
                bot_channel,
                tracks: view.entries.iter().map(TrackSummary::from).collect(),
                paused,
                looping,
            }
        },
        _ => QueueState::Idle,
    }
}

impl TrackSummary {
    /// As [`QueueEntry::names_a_song`].
    #[must_use]
    pub fn names_a_song(&self) -> bool {
        !self.pending || self.artist.is_some() || self.duration.is_some()
    }
}

impl From<&QueueEntry> for TrackSummary {
    fn from(entry: &QueueEntry) -> Self {
        let meta = entry.meta.as_ref();
        Self {
            id: entry.id,
            title: meta.and_then(|m| m.title.clone()),
            artist: meta.and_then(|m| m.artist.clone()),
            url: meta.and_then(|m| m.source_url.clone()),
            duration: meta.and_then(|m| m.duration),
            requester: entry.requester,
            pending: entry.pending,
        }
    }
}

/// `(paused, looping)` for a [`Playback`]; `None` (unknown) is `(false, false)`.
/// A stalled driver never answers, so `playback` is bounded and reads as `None`.
pub fn flags_of_playback(info: Option<&Playback>) -> (bool, bool) {
    info.map_or((false, false), |p| (p.paused, p.looping))
}

/// The voice channel the bot is connected to in `guild_id`, if any.
pub async fn bot_channel(data: &MusicData, guild_id: GuildId) -> Option<ChannelId> {
    data.voices.of(guild_id).channel().await
}

/// Every guild with a connected call, and the channel it is in.
pub async fn active_guilds(data: &MusicData) -> Vec<(GuildId, ChannelId)> {
    data.voices
        .snapshot()
        .await
        .into_iter()
        .filter_map(|(guild, state)| match state {
            VoiceState::Connected(channel) => Some((guild, channel)),
            _ => None,
        })
        .collect()
}

/// Why a move was not made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveRefused {
    /// The bot is not connected in this guild.
    NotPlaying,
    /// A `/gp` game owns playback.
    GameInProgress,
    /// No track with that id is queued (it finished, or was removed).
    Absent,
    /// That track is the one playing; only upcoming tracks move.
    NowPlaying,
    /// That track is part of a locked image. `name`: its owner's, when known.
    Locked { name: Option<String> },
}

/// Move a track by id. The queue messages in Discord are refreshed in the
/// background: they are edited one by one under Discord's per-channel rate
/// limit, and the move is done whether or not they have caught up. Posts no
/// reply: a drag is silent in the channel (owner's decision).
pub async fn move_by_id(
    data: MusicData,
    http: Arc<Http>,
    cache: Arc<Cache>,
    guild_id: GuildId,
    mover: UserId,
    id: Uuid,
    to_upcoming: usize,
) -> Result<usize, MoveRefused> {
    let cx = ops::OpCx {
        data,
        http,
        cache,
        guild_id,
        actor: Actor::web(mover, "move"),
    };
    match ops::move_track(&cx, ops::Target::Id(id), to_upcoming).await {
        Ok(done) => {
            let (moved, settle, connected) = done.into_parts();
            // Settled in the background, as before: queue messages are edited
            // one by one under Discord's rate limit; the move is done regardless.
            tokio::spawn(async move {
                settle.now(&cx, connected).await;
            });
            Ok(moved.to)
        },
        Err(ops::OpRefused::GameInProgress) => Err(MoveRefused::GameInProgress),
        Err(ops::OpRefused::NotConnected) => Err(MoveRefused::NotPlaying),
        Err(ops::OpRefused::Absent) => Err(MoveRefused::Absent),
        Err(ops::OpRefused::NowPlaying) => Err(MoveRefused::NowPlaying),
        Err(ops::OpRefused::Locked { name, .. }) => Err(MoveRefused::Locked { name }),
        Err(other) => {
            tracing::warn!("dashboard move refused: {other:?}");
            Err(MoveRefused::NotPlaying)
        },
    }
}

/// A control the dashboard may run on the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Only if `expect` is still the playing track.
    Skip {
        expect: Uuid,
    },
    Pause,
    Resume,
    Repeat {
        on: bool,
    },
    Remove {
        id: Uuid,
    },
    Shuffle,
}

/// Why a control was not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRefused {
    NotPlaying,
    GameInProgress,
    /// The queue changed under the member: the track is gone, is playing, or
    /// is no longer the one they saw.
    Conflict,
    Failed,
}

impl From<&ops::OpRefused> for ControlRefused {
    fn from(r: &ops::OpRefused) -> Self {
        use ops::OpRefused as R;
        match r {
            R::GameInProgress => Self::GameInProgress,
            R::NotConnected | R::NothingPlaying | R::QueueEmpty => Self::NotPlaying,
            R::Absent | R::NowPlaying | R::Stale => Self::Conflict,
            other => {
                tracing::warn!("dashboard control refused: {other:?}");
                Self::Failed
            },
        }
    }
}

pub use crate::music::ops::At;
pub use crack_common::cards::Echo;
use crack_types::discord::ToRef;
use crack_types::SavedTrack;

/// The audit actor for a control from `via`.
pub(crate) fn actor_for(via: Via, user: UserId, op: &'static str) -> Actor {
    match via {
        Via::Dashboard => Actor::web(user, op),
        Via::Button => Actor::button(user, op),
    }
}

/// Whether `c` changes anything, given the playing track's `(paused, looping)`
/// before it ran. Unknown (`None`) is a change: echoing a no-op is the old
/// behaviour, and staying silent about a real change would be worse.
pub(crate) fn changes(c: Control, before: Option<(bool, bool)>) -> bool {
    match (c, before) {
        (Control::Pause, Some((paused, _))) => !paused,
        (Control::Resume, Some((paused, _))) => paused,
        (Control::Repeat { on }, Some((_, looping))) => on != looping,
        _ => true,
    }
}

/// The playing track's `(paused, looping)`, or `None` when nothing plays or
/// the player does not answer within the bound.
pub(crate) async fn flags_before(queue: &GuildQueue) -> Option<(bool, bool)> {
    let info = queue.playback().await?;
    Some(flags_of_playback(Some(&info)))
}

/// Run a control for `user`, from the dashboard or a button. On success the
/// echo is returned at once, or `None` when the control changed nothing;
/// posting it (if the guild's `control_echoes` is on) and settling happen in
/// the background. The settle is anchored after the echo, so after a skip,
/// pause, resume or repeat the now-playing message is re-rendered below it.
pub async fn control(
    data: MusicData,
    http: Arc<Http>,
    cache: Arc<Cache>,
    guild_id: GuildId,
    user: UserId,
    via: Via,
    c: Control,
) -> Result<Option<Echo>, ControlRefused> {
    let op = match c {
        Control::Skip { .. } => "skip",
        Control::Pause => "pause",
        Control::Resume => "resume",
        Control::Repeat { .. } => "repeat",
        Control::Remove { .. } => "remove",
        Control::Shuffle => "shuffle",
    };
    let cx = ops::OpCx {
        data,
        http,
        cache,
        guild_id,
        actor: actor_for(via, user, op),
    };
    let guard = ops::begin(&cx)
        .await
        .map_err(|r| ControlRefused::from(&r))?;
    // Under the lease, bounded: only pause, resume and repeat echo according
    // to what the track was doing, so only they pay for the read.
    let before = match c {
        Control::Pause | Control::Resume | Control::Repeat { .. } => {
            flags_before(guard.queue()).await
        },
        _ => None,
    };
    let (echo, settle) = run_control(&guard, c, before)
        .await
        .map_err(|r| ControlRefused::from(&r))?;
    // The lease covers the op only; announcing and settling run without it.
    drop(guard);
    let posted = echo.clone();
    tokio::spawn(async move {
        let transport = DiscordTransport {
            http: cx.http.clone(),
            cache: cx.cache.clone(),
        };
        let anchor = match posted {
            Some(echo) => {
                let line = EchoLine {
                    echo,
                    user: user.to_ref(),
                    via,
                };
                cx.data
                    .surface
                    .echo(
                        guild_id,
                        &transport,
                        &CrackedMessage::Echo(Box::new(line)),
                        &RenderCx::now(),
                    )
                    .await
            },
            None => None,
        };
        settle.after(&cx, true, anchor).await;
    });
    Ok(echo)
}

/// Why an add was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddRefused {
    /// The bot is not connected in this guild.
    NotPlaying,
    /// A `/gp` game owns playback.
    GameInProgress,
    Failed,
}

impl From<&ops::OpRefused> for AddRefused {
    fn from(r: &ops::OpRefused) -> Self {
        match r {
            ops::OpRefused::GameInProgress => Self::GameInProgress,
            ops::OpRefused::NotConnected => Self::NotPlaying,
            other => {
                tracing::warn!("dashboard add refused: {other:?}");
                Self::Failed
            },
        }
    }
}

/// The echo for an add that went `at`.
pub(crate) fn add_echo(added: &ops::Added, at: At) -> Echo {
    match at {
        At::End => Echo::Added {
            title: added.title.clone(),
        },
        At::Next => Echo::AddedNext {
            title: added.title.clone(),
        },
    }
}

/// What an add did to the member's queues, in the words they are told it.
fn told(added: &ops::Added, kept: usize) -> Vec<String> {
    let stayed = (added.stayed > 0).then(|| uploads_stayed(added.stayed));
    let dropped = added
        .dropped
        .iter()
        .map(|&songs| queue_made_room(songs, kept));
    stayed.into_iter().chain(dropped).collect()
}

/// Add `track` for `user`, from the dashboard. Returns what only they are to
/// be told of their queues, which the echo in the channel leaves out. Posting it (if the guild's `control_echoes` is on) and settling run in the
/// background, the settle anchored after the echo, as `control` does.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors control(): the surface hands over its whole context"
)]
pub async fn add(
    data: MusicData,
    http: Arc<Http>,
    cache: Arc<Cache>,
    guild_id: GuildId,
    user: UserId,
    member_name: String,
    via: Via,
    track: SavedTrack,
    at: At,
) -> Result<Vec<String>, AddRefused> {
    let cx = ops::OpCx {
        data,
        http,
        cache,
        guild_id,
        actor: actor_for(via, user, "add"),
    };
    let done = ops::add(&cx, track, at, &member_name)
        .await
        .map_err(|r| AddRefused::from(&r))?;
    let echo = add_echo(done.outcome(), at);
    let told = told(done.outcome(), cx.data.rules.limit);
    let (_, settle, connected) = done.into_parts();
    // The lease was released inside `ops::add`; announcing and settling run without it.
    tokio::spawn(async move {
        let transport = DiscordTransport {
            http: cx.http.clone(),
            cache: cx.cache.clone(),
        };
        let line = EchoLine {
            echo,
            user: user.to_ref(),
            via,
        };
        let anchor = cx
            .data
            .surface
            .echo(
                guild_id,
                &transport,
                &CrackedMessage::Echo(Box::new(line)),
                &RenderCx::now(),
            )
            .await;
        settle.after(&cx, connected, anchor).await;
    });
    Ok(told)
}

/// Run `c` under `guard`: the op, and what to echo (`None` when it
/// changed nothing). No Discord.
pub(crate) async fn run_control(
    guard: &QueueGuard,
    c: Control,
    before: Option<(bool, bool)>,
) -> Result<(Option<Echo>, ops::Settle), ops::OpRefused> {
    let changed = changes(c, before);
    let (echo, settle, changed) = match c {
        Control::Skip { expect } => {
            let (s, settle, _) = ops::skip_on(guard, 1, Some(expect)).await?.into_parts();
            (
                Echo::Skipped {
                    title: s.skipped.and_then(|t| t.title),
                },
                settle,
                changed,
            )
        },
        Control::Pause => {
            let (_, settle, _) = ops::pause_on(guard).await?.into_parts();
            (Echo::Paused, settle, changed)
        },
        Control::Resume => {
            let (_, settle, _) = ops::resume_on(guard).await?.into_parts();
            (Echo::Resumed, settle, changed)
        },
        Control::Repeat { on } => {
            let (_, settle, _) = ops::repeat_on(guard, Some(on)).await?.into_parts();
            (Echo::Repeat { on }, settle, changed)
        },
        Control::Remove { id } => {
            let (r, settle, _) = ops::remove_on(guard, ops::Target::Id(id))
                .await?
                .into_parts();
            (
                Echo::Removed {
                    title: r.first.title,
                },
                settle,
                changed,
            )
        },
        Control::Shuffle => {
            let (s, settle, _) = ops::shuffle_on(guard).await?.into_parts();
            // Fewer than two upcoming tracks: nothing moved.
            (Echo::Shuffled, settle, s.count > 0)
        },
    };
    Ok((changed.then_some(echo), settle))
}

#[cfg(test)]
mod test {
    use super::*;
    use serenity::all::{Cache, GuildId, Http};
    use std::sync::Arc;

    const G: GuildId = GuildId::new(1);

    #[test]
    fn add_refusals_map_to_what_the_dashboard_says() {
        use crate::music::ops::OpRefused as R;
        assert_eq!(
            AddRefused::from(&R::GameInProgress),
            AddRefused::GameInProgress
        );
        assert_eq!(AddRefused::from(&R::NotConnected), AddRefused::NotPlaying);
        assert_eq!(AddRefused::from(&R::Invalid("x")), AddRefused::Failed);
    }

    #[test]
    fn the_echo_follows_where_the_track_went() {
        let added = crate::music::ops::Added {
            dropped: Vec::new(),
            stayed: 0,
            title: Some("t".into()),
        };
        assert_eq!(
            add_echo(&added, At::End),
            Echo::Added {
                title: Some("t".into())
            }
        );
        assert_eq!(
            add_echo(&added, At::Next),
            Echo::AddedNext {
                title: Some("t".into())
            }
        );
    }

    /// What the channel reads: the echo, rendered the way `control` posts it.
    fn line(echo: Echo, user: UserId) -> String {
        let msg = CrackedMessage::Echo(Box::new(EchoLine {
            echo,
            user: user.to_ref(),
            via: Via::Dashboard,
        }));
        crack_common::render::description(&crack_common::render::render(&msg, &RenderCx::now()))
            .expect("an echo renders as an embed")
    }

    fn data() -> MusicData {
        crate::music::ops::test_support::test_music_data()
    }

    #[tokio::test]
    async fn the_bot_channel_is_where_the_voice_owner_says() {
        let in_nine = crate::music::ops::test_support::test_music_data_in(ChannelId::new(9));
        assert_eq!(bot_channel(&in_nine, G).await, Some(ChannelId::new(9)));
        assert_eq!(bot_channel(&data(), G).await, None);
    }

    #[tokio::test]
    async fn only_a_connected_guild_is_active() {
        let in_nine = crate::music::ops::test_support::test_music_data_in(ChannelId::new(9));
        assert_eq!(active_guilds(&in_nine).await, vec![(G, ChannelId::new(9))]);
        assert!(active_guilds(&data()).await.is_empty());
    }

    #[tokio::test]
    async fn a_game_hides_the_queue_before_anything_else_is_asked() {
        let d = data();
        d.claim_playback(G, crate::music::PlaybackOwner::Game)
            .unwrap();
        assert!(matches!(queue_state(&d, G).await, QueueState::Hidden));
    }

    #[tokio::test]
    async fn a_game_is_checked_before_the_read_starts() {
        let d = data();
        d.claim_playback(G, crate::music::PlaybackOwner::Game)
            .unwrap();
        let got = unless_a_game(&d, G, async { panic!("the call was read") }).await;
        assert!(matches!(got, QueueState::Hidden));
    }

    #[tokio::test]
    async fn a_game_that_starts_during_the_read_hides_what_it_read() {
        let d = data();
        let got = unless_a_game(&d, G, async {
            // A game claims playback and enqueues while the call is summarized.
            d.claim_playback(G, crate::music::PlaybackOwner::Game)
                .unwrap();
            QueueState::Playing {
                bot_channel: ChannelId::new(2),
                tracks: vec![],
                paused: false,
                looping: false,
            }
        })
        .await;
        assert!(matches!(got, QueueState::Hidden));
    }

    #[test]
    fn flags_read_pause_and_loop_and_default_to_false() {
        let pb = |paused: bool, looping: bool| Playback {
            position: Duration::ZERO,
            play_time: Duration::ZERO,
            playing: !paused,
            paused,
            looping,
        };
        assert_eq!(flags_of_playback(None), (false, false));
        assert_eq!(flags_of_playback(Some(&pb(true, true))), (true, true));
        assert_eq!(flags_of_playback(Some(&pb(false, false))), (false, false));
    }

    #[tokio::test]
    async fn a_stalled_driver_reads_as_neither_paused_nor_looping() {
        // An offline Call::standalone never answers get_info. The outer guard
        // makes a missing timeout fail the test instead of hanging it.
        let (data, _ids, _rx) = crate::music::ops::test_support::queue_of(1).await;
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            data.queues
                .get(crate::music::ops::test_support::GUILD)
                .playback(),
        )
        .await
        .expect("playback outlived TRACK_INFO_TIMEOUT");
        assert_eq!(flags_of_playback(got.as_ref()), (false, false));
        assert_eq!(flags_of_playback(None), (false, false));
    }

    #[test]
    fn a_control_that_would_change_nothing_is_not_a_change() {
        // (paused, looping) before the control ran.
        assert!(!changes(Control::Pause, Some((true, false))));
        assert!(changes(Control::Pause, Some((false, false))));
        assert!(!changes(Control::Resume, Some((false, true))));
        assert!(changes(Control::Resume, Some((true, true))));
        assert!(!changes(Control::Repeat { on: true }, Some((false, true))));
        assert!(changes(Control::Repeat { on: true }, Some((false, false))));
        assert!(!changes(Control::Repeat { on: false }, Some((true, false))));
        // Unknown state: echo, as before.
        assert!(changes(Control::Pause, None));
        assert!(changes(Control::Repeat { on: false }, None));
        // Skip and remove always change something (a stale skip is refused).
        assert!(changes(
            Control::Skip {
                expect: uuid::Uuid::nil()
            },
            Some((true, true))
        ));
    }

    #[test]
    fn a_button_acts_as_a_button_and_the_dashboard_as_the_web() {
        let b = actor_for(Via::Button, UserId::new(9), "skip");
        assert_eq!(b.source(), crate::music::audit::Source::Button);
        assert_eq!(b.command(), "button skip");
        let w = actor_for(Via::Dashboard, UserId::new(9), "skip");
        assert_eq!(w.source(), crate::music::audit::Source::Web);
        assert_eq!(w.command(), "dashboard skip");
    }

    #[tokio::test]
    async fn no_call_is_idle() {
        assert!(matches!(queue_state(&data(), G).await, QueueState::Idle));
        assert_eq!(bot_channel(&data(), G).await, None);
        assert!(active_guilds(&data()).await.is_empty());
    }

    #[tokio::test]
    async fn a_game_refuses_a_move_before_the_call_is_looked_up() {
        let d = data();
        d.claim_playback(G, crate::music::PlaybackOwner::Game)
            .unwrap();
        let http = Arc::new(Http::new(crack_types::get_valid_token()));
        let got = move_by_id(
            d,
            http,
            Arc::new(Cache::default()),
            G,
            UserId::new(9),
            uuid::Uuid::from_u128(1),
            0,
        )
        .await;
        assert_eq!(got, Err(MoveRefused::GameInProgress));
    }

    #[tokio::test]
    async fn a_move_with_no_call_is_not_playing() {
        let http = Arc::new(Http::new(crack_types::get_valid_token()));
        let got = move_by_id(
            data(),
            http,
            Arc::new(Cache::default()),
            G,
            UserId::new(9),
            uuid::Uuid::from_u128(1),
            0,
        )
        .await;
        assert_eq!(got, Err(MoveRefused::NotPlaying));
    }

    #[test]
    fn refusals_map_to_control_answers() {
        use crate::music::ops::OpRefused as R;
        for (r, want) in [
            (R::GameInProgress, ControlRefused::GameInProgress),
            (R::NotConnected, ControlRefused::NotPlaying),
            (R::NothingPlaying, ControlRefused::NotPlaying),
            (R::QueueEmpty, ControlRefused::NotPlaying),
            (R::Absent, ControlRefused::Conflict),
            (R::NowPlaying, ControlRefused::Conflict),
            (R::Stale, ControlRefused::Conflict),
            (
                R::Failed(crate::music::ops::Failure::Pause),
                ControlRefused::Failed,
            ),
        ] {
            assert_eq!(ControlRefused::from(&r), want, "{r:?}");
        }
    }

    #[test]
    fn echo_lines_name_the_track_and_the_member() {
        let u = UserId::new(42);
        assert_eq!(
            line(
                Echo::Skipped {
                    title: Some("Song".into())
                },
                u
            ),
            "⏭ Skipped **Song** from the dashboard — <@42>"
        );
        assert_eq!(line(Echo::Paused, u), "⏸ Paused from the dashboard — <@42>");
        assert_eq!(
            line(Echo::Resumed, u),
            "▶ Resumed from the dashboard — <@42>"
        );
        assert_eq!(
            line(Echo::Repeat { on: true }, u),
            "🔁 Repeat on from the dashboard — <@42>"
        );
        assert_eq!(
            line(Echo::Repeat { on: false }, u),
            "🔁 Repeat off from the dashboard — <@42>"
        );
        assert_eq!(
            line(Echo::Removed { title: None }, u),
            "🗑 Removed from the dashboard — <@42>"
        );
        assert_eq!(
            line(Echo::Shuffled, u),
            "🔀 Shuffled the queue from the dashboard — <@42>"
        );
        assert_eq!(
            line(Echo::Skipped { title: None }, u),
            "⏭ Skipped from the dashboard — <@42>"
        );
    }

    /// 🔑 `escape` backslashes markdown and `<` (so `<@id>` cannot form); a bare
    /// `@everyone` is left alone, and cannot ping from an embed.
    #[test]
    fn a_title_cannot_inject_markdown_or_a_mention() {
        let u = UserId::new(42);
        let l = line(
            Echo::Skipped {
                title: Some("**x** <@7> [a](b)\nz".into()),
            },
            u,
        );
        assert_eq!(
            l,
            r"⏭ Skipped **\*\*x\*\* \<\@7\> \[a\](b) z** from the dashboard — <@42>"
        );
    }

    #[tokio::test]
    async fn a_game_refuses_a_control_before_the_call_is_looked_up() {
        let d = data();
        d.claim_playback(G, crate::music::PlaybackOwner::Game)
            .unwrap();
        let http = Arc::new(Http::new(crack_types::get_valid_token()));
        let got = control(
            d,
            http,
            Arc::new(Cache::default()),
            G,
            UserId::new(9),
            Via::Dashboard,
            Control::Pause,
        )
        .await;
        assert_eq!(got, Err(ControlRefused::GameInProgress));
    }

    #[tokio::test]
    async fn a_control_with_no_call_is_not_playing() {
        let http = Arc::new(Http::new(crack_types::get_valid_token()));
        let got = control(
            data(),
            http,
            Arc::new(Cache::default()),
            G,
            UserId::new(9),
            Via::Dashboard,
            Control::Shuffle,
        )
        .await;
        assert_eq!(got, Err(ControlRefused::NotPlaying));
    }

    /// 🔑 A title of any length still fits a Discord embed description.
    #[test]
    fn what_an_add_did_to_the_queues_is_told_in_words() {
        let added = crate::music::ops::Added {
            title: None,
            dropped: vec![2],
            stayed: 1,
        };
        assert_eq!(
            super::told(&added, 2),
            [
                "1 uploaded file stayed behind.",
                "Your oldest saved queue (2 songs) was dropped to make room. \
                 You can keep 2: see `/myqueue show`.",
            ]
        );
    }

    #[test]
    fn a_long_title_is_cut_before_it_is_escaped() {
        let u = UserId::new(42);
        let l = line(
            Echo::Removed {
                title: Some("a".repeat(5000)),
            },
            u,
        );
        assert!(l.chars().count() <= 4096, "{} chars", l.chars().count());
        assert!(l.contains(&format!("**{}…**", "a".repeat(60))), "{l}");
        assert!(l.ends_with("<@42>"), "{l}");
    }

    mod dispatch {
        use super::super::{run_control, Control, Echo};
        use crate::music::{
            audit::Action,
            ops::{test_support::*, OpRefused, Settle},
        };

        /// Ruling R9 (was `Settle::Nothing`): the status re-renders below the
        /// echo with its progress line brought up to date, as after a skip.
        #[tokio::test]
        async fn pause_pauses_and_echoes_paused() {
            let (data, _, mut rx) = queue_of(2).await;
            let g = guard(&data).await;
            let (echo, settle) = run_control(&g, Control::Pause, None).await.unwrap();
            assert_eq!(echo, Some(Echo::Paused));
            assert_eq!(settle, Settle::NowPlaying);
            assert_eq!(recorded(&mut rx), vec![Action::Pause]);
        }

        #[tokio::test]
        async fn resume_resumes_and_echoes_resumed() {
            let (data, _, mut rx) = queue_of(2).await;
            let g = guard(&data).await;
            let (echo, settle) = run_control(&g, Control::Resume, None).await.unwrap();
            assert_eq!(echo, Some(Echo::Resumed));
            assert_eq!(settle, Settle::NowPlaying);
            assert_eq!(recorded(&mut rx), vec![Action::Resume]);
        }

        /// Sets, never toggles: a toggle reads `get_info`, which an offline
        /// call never answers, so it would fail (the outer timeout guards a hang).
        #[tokio::test]
        async fn repeat_sets_what_was_asked_and_echoes_it() {
            let (data, _, mut rx) = queue_of(1).await;
            let g = guard(&data).await;
            let (echo, settle) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                run_control(&g, Control::Repeat { on: true }, None),
            )
            .await
            .expect("repeat hung")
            .unwrap();
            assert_eq!(echo, Some(Echo::Repeat { on: true }));
            assert_eq!(settle, Settle::NowPlaying);
            assert_eq!(recorded(&mut rx), vec![Action::Repeat { on: true }]);
            let (echo, _) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                run_control(&g, Control::Repeat { on: false }, None),
            )
            .await
            .expect("repeat hung")
            .unwrap();
            assert_eq!(echo, Some(Echo::Repeat { on: false }));
            assert_eq!(recorded(&mut rx), vec![Action::Repeat { on: false }]);
        }

        #[tokio::test]
        async fn remove_takes_out_that_track_and_names_it() {
            let (data, ids, _) = queue_of(4).await;
            let g = guard(&data).await;
            let (echo, settle) = run_control(&g, Control::Remove { id: ids[2] }, None)
                .await
                .unwrap();
            assert_eq!(
                echo,
                Some(Echo::Removed {
                    title: Some("t2".into())
                })
            );
            assert_eq!(settle, Settle::QueueMessages);
            assert_eq!(ids_of(&data).await, vec![ids[0], ids[1], ids[3]]);
        }

        #[tokio::test]
        async fn skip_advances_and_names_what_it_skipped() {
            let (data, ids, _) = queue_of(3).await;
            let g = guard(&data).await;
            let (echo, settle) = run_control(&g, Control::Skip { expect: ids[0] }, None)
                .await
                .unwrap();
            assert_eq!(
                echo,
                Some(Echo::Skipped {
                    title: Some("t0".into())
                })
            );
            assert_eq!(settle, Settle::NowPlaying);
            assert_eq!(ids_of(&data).await, ids[1..].to_vec());
        }

        #[tokio::test]
        async fn a_stale_skip_is_refused_and_changes_nothing() {
            let (data, ids, mut rx) = queue_of(3).await;
            let g = guard(&data).await;
            let got = run_control(&g, Control::Skip { expect: ids[1] }, None).await;
            assert!(matches!(got, Err(OpRefused::Stale)), "{got:?}");
            assert_eq!(ids_of(&data).await, ids);
            assert!(recorded(&mut rx).is_empty());
        }

        /// A redundant pause (a stale tab, an old status message) still pauses
        /// and still settles, but there is nothing to echo.
        #[tokio::test]
        async fn a_pause_of_a_paused_track_echoes_nothing() {
            let (data, _, mut rx) = queue_of(2).await;
            let g = guard(&data).await;
            let (echo, settle) = run_control(&g, Control::Pause, Some((true, false)))
                .await
                .unwrap();
            assert_eq!(echo, None);
            assert_eq!(settle, Settle::NowPlaying);
            assert_eq!(recorded(&mut rx), vec![Action::Pause]);
        }

        #[tokio::test]
        async fn shuffling_one_track_echoes_nothing() {
            let (data, _, _) = queue_of(1).await;
            let g = guard(&data).await;
            let (echo, _) = run_control(&g, Control::Shuffle, None).await.unwrap();
            assert_eq!(echo, None);
        }

        /// Plan 2026-10-07-now-playing-buttons, Review Focus 5: a driver that never answers must not hang the
        /// before-read.
        #[tokio::test]
        async fn the_before_read_of_a_stalled_driver_is_unknown_within_the_bound() {
            let (data, _, _) = queue_of(1).await;
            let got = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                super::super::flags_before(&data.queues.get(GUILD)),
            )
            .await
            .expect("flags_before outlived TRACK_INFO_TIMEOUT");
            assert_eq!(got, None);
        }

        #[tokio::test]
        async fn shuffle_keeps_the_playing_track_first() {
            let (data, ids, _) = queue_of(6).await;
            let g = guard(&data).await;
            let (echo, settle) = run_control(&g, Control::Shuffle, None).await.unwrap();
            assert_eq!(echo, Some(Echo::Shuffled));
            assert_eq!(settle, Settle::QueueMessages);
            let after = ids_of(&data).await;
            assert_eq!(after[0], ids[0]);
            let mut sorted = after.clone();
            sorted.sort();
            let mut want = ids.clone();
            want.sort();
            assert_eq!(sorted, want);
        }
    }
}
