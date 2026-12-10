//! Playback ops. Pause, resume, seek and repeat change what the now-playing
//! status shows (its progress line), so they settle `NowPlaying` (ruling R9);
//! volume is shown nowhere, and settles `Nothing`.
use super::{
    begin, connected_call, Arc, Call, Done, Failure, GuildId, MusicData, Mutex, OpCx, OpRefused,
    QueueGuard, Settle,
};
use crate::music::{
    audit::Action,
    queue::{pause_queue, resume_queue, set_current_volume},
    view::SeekOutcome,
};
use crack_common::message::CrackedMessage;
use crack_guild::operations::GuildSettingsOperations;
use std::time::Duration;

/// A stalled driver must not stall `/volume`, nor the repeat toggle, which
/// asks the track while it holds the lease.
pub const TRACK_INFO_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a seek may take to confirm. Seeking a YouTube or HTTP input can
/// re-request the stream, which takes seconds; the lease is released before
/// this wait, so only `/seek` itself waits it out. Past it, the seek is
/// reported as unfinished ([`OpRefused::SeekTimedOut`]).
pub const SEEK_TIMEOUT: Duration = Duration::from_secs(10);
/// The track volume shown when the track cannot be asked.
const FALLBACK_TRACK_VOLUME: f32 = 0.1;

#[derive(Debug)]
pub struct Paused;
#[derive(Debug)]
pub struct Resumed;
#[derive(Debug)]
pub struct Sought {
    pub to: Duration,
}
/// Fractions: 0.5 = 50%.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeSet {
    pub old: f32,
    pub new: f32,
}
/// Fractions: 0.5 = 50%.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeNow {
    pub setting: f32,
    pub track: f32,
}
#[derive(Debug)]
pub struct Repeat {
    pub on: bool,
}

impl Paused {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Pause
    }
}
impl Resumed {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Resume
    }
}
impl VolumeSet {
    pub fn description(&self) -> String {
        format!(
            "Volume changed from {:.0}% to {:.0}%",
            self.old * 100.0,
            self.new * 100.0
        )
    }
}
impl Repeat {
    pub fn message(&self) -> CrackedMessage {
        if self.on {
            CrackedMessage::LoopEnable
        } else {
            CrackedMessage::LoopDisable
        }
    }
}

pub async fn pause(cx: &OpCx) -> Result<Done<Paused>, OpRefused> {
    let (g, call) = begin(cx).await?;
    pause_on(&g, &call).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub async fn pause_on(g: &QueueGuard, call: &Arc<Mutex<Call>>) -> Result<Done<Paused>, OpRefused> {
    if g.queue().is_empty() {
        return Err(OpRefused::NothingPlaying);
    }
    pause_queue(g)
        .await
        .map_err(|_| OpRefused::Failed(Failure::Pause))?;
    Ok(Done {
        outcome: Paused,
        // "Paused at 1:12", not an end time Discord counts down past.
        settle: Settle::NowPlaying,
        call: Some(call.clone()),
    })
}

pub async fn resume(cx: &OpCx) -> Result<Done<Resumed>, OpRefused> {
    let (g, call) = begin(cx).await?;
    resume_on(&g, &call).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub(crate) async fn resume_on(
    g: &QueueGuard,
    call: &Arc<Mutex<Call>>,
) -> Result<Done<Resumed>, OpRefused> {
    if g.queue().is_empty() {
        return Err(OpRefused::NothingPlaying);
    }
    resume_queue(g)
        .await
        .map_err(|_| OpRefused::Failed(Failure::Resume))?;
    Ok(Done {
        outcome: Resumed,
        // The end time moved by however long the track sat paused.
        settle: Settle::NowPlaying,
        call: Some(call.clone()),
    })
}

/// `None` toggles; `Some(on)` sets.
pub async fn repeat(cx: &OpCx, on: Option<bool>) -> Result<Done<Repeat>, OpRefused> {
    let (g, call) = begin(cx).await?;
    repeat_on(&g, &call, on).await
}

pub async fn repeat_on(
    g: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    on: Option<bool>,
) -> Result<Done<Repeat>, OpRefused> {
    let queue = g.queue();
    if !queue.has_current() {
        return Err(OpRefused::NothingPlaying);
    }
    // The queue knows whether it repeats: no question to the player, so
    // nothing here can stall under the lease.
    let on = on.unwrap_or(!queue.looping());
    if !queue.set_looping(on) {
        return Err(OpRefused::NothingPlaying);
    }
    g.record(Action::Repeat { on }).await;
    Ok(Done {
        outcome: Repeat { on },
        // "on repeat" in place of the end time, or the end time back.
        settle: Settle::NowPlaying,
        call: Some(call.clone()),
    })
}

/// Seek the playing track. The lease covers only sending the seek: the wait
/// for the driver to confirm it (up to [`SEEK_TIMEOUT`]) holds nothing, so
/// `/play`, autopause and every other op do not queue behind a slow input.
pub async fn seek(cx: &OpCx, to: Duration) -> Result<Done<Sought>, OpRefused> {
    let (g, call) = begin(cx).await?;
    seek_on(g, &call, to, SEEK_TIMEOUT).await
}

/// Takes the guard by value: it is dropped once the seek is sent, before
/// the wait.
pub(crate) async fn seek_on(
    g: QueueGuard,
    call: &Arc<Mutex<Call>>,
    to: Duration,
    limit: Duration,
) -> Result<Done<Sought>, OpRefused> {
    let queue = g.queue().clone();
    let id = queue.current().ok_or(OpRefused::NothingPlaying)?.id;
    // 🔑 Release the lease before waiting on the player.
    drop(g);
    match queue.seek(id, to, Some(limit)).await {
        SeekOutcome::Done => Ok(sought(call, to)),
        SeekOutcome::Failed => Err(OpRefused::SeekFailed(
            "the player did not take the seek".to_owned(),
        )),
        SeekOutcome::TimedOut => Err(OpRefused::SeekTimedOut),
    }
}

/// A confirmed seek. Split out so its settle is pinned without a driver: an
/// offline call never confirms one.
fn sought(call: &Arc<Mutex<Call>>, to: Duration) -> Done<Sought> {
    Done {
        outcome: Sought { to },
        // The end time is wherever the track now is plus what is left.
        settle: Settle::NowPlaying,
        call: Some(call.clone()),
    }
}

/// Set the volume to `percent`% in settings and on the playing track.
/// Volume changes no queue order, so it takes no lease: a `/gp` game must
/// not block it (the old `/volume` never took one either).
pub async fn volume(cx: &OpCx, percent: u32) -> Result<Done<VolumeSet>, OpRefused> {
    let call = connected_call(&cx.data.songbird, cx.guild_id, None)
        .await
        .ok_or(OpRefused::NotConnected)?;
    volume_on(&call, &cx.data, cx.guild_id, percent).await
}

pub(crate) async fn volume_on(
    call: &Arc<Mutex<Call>>,
    data: &MusicData,
    guild: GuildId,
    percent: u32,
) -> Result<Done<VolumeSet>, OpRefused> {
    let new = percent as f32 / 100.0;
    let old = data.guild.set_volume(guild, new).await;
    set_current_volume(&data.queues.get(guild), new);
    Ok(Done {
        outcome: VolumeSet { old, new },
        settle: Settle::Nothing,
        call: Some(call.clone()),
    })
}

/// A read: no lease, nothing to settle.
pub async fn volume_now(cx: &OpCx) -> Result<VolumeNow, OpRefused> {
    connected_call(&cx.data.songbird, cx.guild_id, None)
        .await
        .ok_or(OpRefused::NotConnected)?;
    let setting = cx.data.guild.get_volume(cx.guild_id).await.0;
    let track = track_volume(&cx.data.queues.get(cx.guild_id)).await;
    Ok(VolumeNow { setting, track })
}

/// The playing track's volume as the player reports it, else the fallback.
async fn track_volume(queue: &crate::music::guild_queue::GuildQueue) -> f32 {
    queue
        .progress()
        .await
        .map_or(FALLBACK_TRACK_VOLUME, |p| p.volume)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::{audit::Action, ops::test_support::*};
    use std::time::Duration;
    use tokio::time::timeout;

    /// Ruling R9 (was `..._settle_nothing`): the status re-renders, so it says
    /// "Paused at 1:12" while paused and a fresh end time once resumed.
    #[tokio::test]
    async fn pause_and_resume_record_and_settle_now_playing() {
        let (data, _, mut rx) = queue_of(2).await;
        let call = offline_call();
        let g = guard(&data).await;
        let done = pause_on(&g, &call).await.unwrap();
        assert_eq!(*done.settle(), Settle::NowPlaying);
        let done = resume_on(&g, &call).await.unwrap();
        assert_eq!(*done.settle(), Settle::NowPlaying);
        assert_eq!(recorded(&mut rx), vec![Action::Pause, Action::Resume]);
    }

    /// Ruling R9: a seek moves the end time. Offline the driver never
    /// confirms a seek, so the confirmed result is pinned directly.
    #[tokio::test]
    async fn a_confirmed_seek_settles_now_playing() {
        let call = offline_call();
        let done = sought(&call, Duration::from_secs(5));
        assert_eq!(*done.settle(), Settle::NowPlaying);
        assert_eq!(done.outcome().to, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn pausing_an_empty_queue_is_nothing_playing() {
        let (data, _, mut rx) = queue_of(0).await;
        let call = offline_call();
        let g = guard(&data).await;
        assert!(matches!(
            pause_on(&g, &call).await,
            Err(OpRefused::NothingPlaying)
        ));
        assert!(matches!(
            resume_on(&g, &call).await,
            Err(OpRefused::NothingPlaying)
        ));
        assert!(recorded(&mut rx).is_empty());
    }

    /// Ruling R9: either way the status re-renders, "on repeat" in place of
    /// an end time, or the end time back.
    #[tokio::test]
    async fn repeat_sets_explicitly_and_records_what_it_set() {
        let (data, _, mut rx) = queue_of(1).await;
        let call = offline_call();
        let g = guard(&data).await;
        let on = repeat_on(&g, &call, Some(true)).await.unwrap();
        assert!(on.outcome().on);
        assert_eq!(*on.settle(), Settle::NowPlaying);
        let off = repeat_on(&g, &call, Some(false)).await.unwrap();
        assert!(!off.outcome().on);
        assert_eq!(*off.settle(), Settle::NowPlaying);
        assert_eq!(
            recorded(&mut rx),
            vec![Action::Repeat { on: true }, Action::Repeat { on: false }]
        );
    }

    #[tokio::test]
    async fn repeat_with_nothing_playing_is_refused() {
        let (data, _, _) = queue_of(0).await;
        let call = offline_call();
        let g = guard(&data).await;
        assert!(matches!(
            repeat_on(&g, &call, Some(true)).await,
            Err(OpRefused::NothingPlaying)
        ));
    }

    #[tokio::test]
    async fn volume_reports_the_real_old_value() {
        use crack_guild::{operations::GuildSettingsOperations, settings::GuildSettings};
        let (data, _, _) = queue_of(0).await;
        data.guild.guild_settings_map.write().await.insert(
            GUILD,
            GuildSettings::new(crack_types::discord::ToRef::to_ref(&GUILD), None, None),
        );
        data.guild.set_volume(GUILD, 0.3).await;
        let old = data.guild.set_volume(GUILD, 0.7).await;
        assert_eq!(old, 0.3);
        assert_eq!(data.guild.get_volume(GUILD).await.0, 0.7);
    }

    #[tokio::test]
    async fn setting_volume_never_creates_settings() {
        use crack_guild::{operations::GuildSettingsOperations, settings::DEFAULT_VOLUME_LEVEL};
        let (data, _, _) = queue_of(0).await;
        assert_eq!(
            data.guild.set_volume(GUILD, 0.7).await,
            DEFAULT_VOLUME_LEVEL
        );
        assert!(data
            .guild
            .guild_settings_map
            .read()
            .await
            .get(&GUILD)
            .is_none());
    }

    #[tokio::test]
    async fn volume_op_returns_old_and_new_as_fractions() {
        use crack_guild::{operations::GuildSettingsOperations, settings::GuildSettings};
        let (data, _, mut rx) = queue_of(1).await;
        let call = offline_call();
        data.guild.guild_settings_map.write().await.insert(
            GUILD,
            GuildSettings::new(crack_types::discord::ToRef::to_ref(&GUILD), None, None),
        );
        data.guild.set_volume(GUILD, 0.3).await;
        let done = volume_on(&call, &data, GUILD, 70).await.unwrap();
        assert_eq!(*done.settle(), Settle::Nothing);
        assert_eq!(*done.outcome(), VolumeSet { old: 0.3, new: 0.7 });
        assert_eq!(data.guild.get_volume(GUILD).await.0, 0.7);
        assert!(recorded(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn seeking_nothing_is_refused() {
        let (data, _, _) = queue_of(0).await;
        let call = offline_call();
        let g = guard(&data).await;
        assert!(matches!(
            seek_on(g, &call, Duration::from_secs(5), SEEK_TIMEOUT).await,
            Err(OpRefused::NothingPlaying)
        ));
    }

    /// Fails instead of hanging when a guarded wait never ends.
    const HANG_GUARD: Duration = Duration::from_secs(5);

    /// A player that never confirms a seek.
    struct SeekNeverConfirms;

    #[serenity::async_trait]
    impl crate::music::player::Player for SeekNeverConfirms {
        async fn play(&self, _req: crate::music::player::PlayRequest) {}
        async fn prepare(&self, _req: crate::music::player::PlayRequest) {}
        async fn forget_prepared(&self) {}
        async fn stop(&self, _id: uuid::Uuid) {}
        async fn pause(&self) {}
        async fn resume(&self) {}
        async fn set_volume(&self, _volume: f32) {}
        async fn set_looping(&self, _on: bool) {}
        async fn seek(
            &self,
            _id: uuid::Uuid,
            _to: Duration,
        ) -> Result<(), crate::music::view::TrackGone> {
            std::future::pending().await
        }
        async fn progress(&self, _id: uuid::Uuid) -> Option<crate::music::player::Progress> {
            None
        }
        async fn voice_channel(&self) -> Option<serenity::all::ChannelId> {
            None
        }
    }

    #[tokio::test]
    async fn a_seek_releases_the_lease_before_it_waits() {
        let factory: crate::music::player::PlayerFactory =
            Arc::new(|_guild, _events| Arc::new(SeekNeverConfirms));
        let base = test_music_data();
        let data = MusicData {
            queues: crate::music::guild_queue::Queues::new(base.voices.clone(), factory),
            ..base
        };
        let _ids = queue_on(&data, 1).await;
        let call = offline_call();
        let g = guard(&data).await;
        let limit = Duration::from_millis(1500);
        let seek = tokio::spawn({
            let call = call.clone();
            async move { seek_on(g, &call, Duration::from_secs(5), limit).await }
        });
        // The lease must be free well before the seek's wait ends.
        let next = timeout(Duration::from_millis(750), guard(&data)).await;
        assert!(next.is_ok(), "the seek held the lease while it waited");
        drop(next);
        let got = timeout(HANG_GUARD, seek).await.expect("seek hung").unwrap();
        assert!(
            matches!(got, Err(OpRefused::SeekTimedOut)),
            "{:?}",
            got.as_ref().err()
        );
    }

    #[tokio::test]
    async fn a_seek_goes_to_the_current_track() {
        let (data, ids, _rx) = queue_of(2).await;
        let call = offline_call();
        let g = guard(&data).await;
        let done = seek_on(g, &call, Duration::from_secs(5), SEEK_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(*done.settle(), Settle::NowPlaying);
        assert_eq!(
            fake_player(&data).calls().last(),
            Some(&crate::music::player::FakeCall::Seek(
                ids[0],
                Duration::from_secs(5)
            ))
        );
    }

    #[tokio::test]
    async fn a_seek_the_player_refuses_is_seek_failed() {
        let (data, _ids, _rx) = queue_of(1).await;
        let call = offline_call();
        fake_player(&data).set_seek_result(Err(crate::music::view::TrackGone("no".into())));
        let g = guard(&data).await;
        assert!(matches!(
            seek_on(g, &call, Duration::from_secs(5), SEEK_TIMEOUT).await,
            Err(OpRefused::SeekFailed(_))
        ));
    }

    /// With no `get_info` to ask, the toggle reads the queue's own flag, so
    /// nothing under the lease can stall.
    #[tokio::test]
    async fn the_repeat_toggle_flips_the_queues_own_flag() {
        let (data, _, mut rx) = queue_of(1).await;
        let call = offline_call();
        let g = guard(&data).await;
        let on = repeat_on(&g, &call, None).await.unwrap();
        assert!(on.outcome().on);
        assert!(data.queues.get(GUILD).looping());
        let off = repeat_on(&g, &call, None).await.unwrap();
        assert!(!off.outcome().on);
        assert!(!data.queues.get(GUILD).looping());
        assert_eq!(
            recorded(&mut rx),
            vec![Action::Repeat { on: true }, Action::Repeat { on: false }]
        );
        use crate::music::player::FakeCall;
        data.queues.get(GUILD).settled().await;
        let calls = fake_player(&data).calls();
        assert!(calls.contains(&FakeCall::Looping(true)), "{calls:?}");
        assert!(calls.contains(&FakeCall::Looping(false)), "{calls:?}");
    }

    #[tokio::test]
    async fn volume_is_stored_and_sent_to_the_player() {
        let (data, _, _rx) = queue_of(1).await;
        let call = offline_call();
        let _done = volume_on(&call, &data, GUILD, 70).await.unwrap();
        data.queues.get(GUILD).settled().await;
        assert!(fake_player(&data)
            .calls()
            .contains(&crate::music::player::FakeCall::Volume(0.7)));
    }

    #[tokio::test]
    async fn the_track_volume_is_the_players_or_the_fallback() {
        let (data, _, _rx) = queue_of(1).await;
        let cx = OpCx {
            data: data.clone(),
            ..cx_without_call()
        };
        // No call is registered with songbird here: volume_now is a read of a
        // connected guild, so it is refused before it reads the player.
        assert!(matches!(
            volume_now(&cx).await,
            Err(OpRefused::NotConnected)
        ));
        let queue = data.queues.get(GUILD);
        let player = fake_player(&data);
        player.set_progress(Some(crate::music::player::Progress {
            position: Duration::ZERO,
            play_time: Duration::ZERO,
            volume: 0.42,
        }));
        assert_eq!(track_volume(&queue).await, 0.42);
        player.set_progress(None);
        assert_eq!(track_volume(&queue).await, FALLBACK_TRACK_VOLUME);
        let (empty, _, _rx) = queue_of(0).await;
        assert_eq!(
            track_volume(&empty.queues.get(GUILD)).await,
            FALLBACK_TRACK_VOLUME
        );
    }

    #[tokio::test]
    async fn volume_is_not_blocked_by_a_game() {
        let cx = cx_without_call();
        cx.data
            .claim_playback(cx.guild_id, crate::music::PlaybackOwner::Game)
            .unwrap();
        // A lease would refuse GameInProgress; volume must reach the call lookup.
        assert!(matches!(
            volume(&cx, 50).await,
            Err(OpRefused::NotConnected)
        ));
    }

    #[tokio::test]
    async fn volume_and_seek_with_no_call_are_not_connected() {
        let cx = cx_without_call();
        assert!(matches!(
            volume(&cx, 50).await,
            Err(OpRefused::NotConnected)
        ));
        assert!(matches!(
            seek(&cx, Duration::from_secs(1)).await,
            Err(OpRefused::NotConnected)
        ));
        assert!(matches!(
            volume_now(&cx).await,
            Err(OpRefused::NotConnected)
        ));
    }

    #[test]
    fn the_volume_reply_names_old_and_new() {
        assert_eq!(
            VolumeSet { old: 0.3, new: 0.7 }.description(),
            "Volume changed from 30% to 70%"
        );
    }
}
