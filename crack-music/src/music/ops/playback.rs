//! Playback ops. Pause, resume, seek and repeat change what the now-playing
//! status shows (its progress line), so they settle `NowPlaying` (ruling R9);
//! volume is shown nowhere, and settles `Nothing`.
#![expect(
    clippy::disallowed_types,
    reason = "ops control the current track through its songbird handle (loop state)"
)]
use super::{
    begin, connected_call, Arc, Call, Done, Failure, GuildId, MusicData, Mutex, OpCx, OpRefused,
    QueueGuard, Settle,
};
use crate::music::{
    audit::Action,
    queue::{pause_queue, resume_queue, songbird_queue},
};
use crack_common::message::CrackedMessage;
use crack_guild::operations::GuildSettingsOperations;
use songbird::tracks::{LoopState, TrackCallback, TrackHandle};
use std::time::Duration;
use tokio::time::timeout;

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
    let handler = call.lock().await;
    if handler.queue().is_empty() {
        return Err(OpRefused::NothingPlaying);
    }
    pause_queue(g, &handler).map_err(|_| OpRefused::Failed(Failure::Pause))?;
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
    let handler = call.lock().await;
    if handler.queue().is_empty() {
        return Err(OpRefused::NothingPlaying);
    }
    resume_queue(g, &handler).map_err(|_| OpRefused::Failed(Failure::Resume))?;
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
    let (track, voice) = {
        let handler = call.lock().await;
        (
            songbird_queue(&handler)
                .current()
                .ok_or(OpRefused::NothingPlaying)?,
            handler.current_channel(),
        )
    };
    let on = match on {
        Some(on) => on,
        None => {
            // 🔑 Under the lease: a stalled driver must not hold it forever.
            let info = timeout(TRACK_INFO_TIMEOUT, track.get_info())
                .await
                .map_err(|_| OpRefused::Failed(Failure::Loop))?
                .map_err(|_| OpRefused::Failed(Failure::Loop))?;
            info.loops != LoopState::Infinite
        },
    };
    let set = if on {
        TrackHandle::enable_loop(&track)
    } else {
        TrackHandle::disable_loop(&track)
    };
    set.map_err(|_| OpRefused::Failed(Failure::Loop))?;
    g.record(voice, Action::Repeat { on });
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
    let callback = seek_send(&g, call, to).await?;
    // 🔑 Release the lease before waiting on the driver.
    drop(g);
    match timeout(limit, callback.result_async()).await {
        Ok(Ok(_)) => Ok(sought(call, to)),
        Ok(Err(e)) => Err(OpRefused::SeekFailed(e)),
        Err(_) => Err(OpRefused::SeekTimedOut),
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

/// Send the seek under the lease; the returned callback is awaited without it.
pub(crate) async fn seek_send(
    _g: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    to: Duration,
) -> Result<TrackCallback<Duration>, OpRefused> {
    let track = songbird_queue(&*call.lock().await)
        .current()
        .ok_or(OpRefused::NothingPlaying)?;
    Ok(track.seek(to))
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
    let current = songbird_queue(&*call.lock().await).current();
    if let Some(track) = current {
        if let Err(e) = track.set_volume(new) {
            tracing::warn!("could not set the track volume: {e}");
        }
    }
    Ok(Done {
        outcome: VolumeSet { old, new },
        settle: Settle::Nothing,
        call: Some(call.clone()),
    })
}

/// A read: no lease, nothing to settle.
pub async fn volume_now(cx: &OpCx) -> Result<VolumeNow, OpRefused> {
    let call = connected_call(&cx.data.songbird, cx.guild_id, None)
        .await
        .ok_or(OpRefused::NotConnected)?;
    let setting = cx.data.guild.get_volume(cx.guild_id).await.0;
    let current = songbird_queue(&*call.lock().await).current();
    let track = match current {
        Some(track) => match timeout(TRACK_INFO_TIMEOUT, track.get_info()).await {
            Ok(Ok(info)) => info.volume,
            Ok(Err(e)) => {
                tracing::warn!("could not read the track volume: {e}");
                FALLBACK_TRACK_VOLUME
            },
            Err(_) => {
                tracing::warn!("reading the track volume timed out");
                FALLBACK_TRACK_VOLUME
            },
        },
        None => FALLBACK_TRACK_VOLUME,
    };
    Ok(VolumeNow { setting, track })
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::{audit::Action, ops::test_support::*};
    use std::time::Duration;

    /// Ruling R9 (was `..._settle_nothing`): the status re-renders, so it says
    /// "Paused at 1:12" while paused and a fresh end time once resumed.
    #[tokio::test]
    async fn pause_and_resume_record_and_settle_now_playing() {
        let (data, call, _, mut rx) = queue_of(2).await;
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
        let (data, call, _, mut rx) = queue_of(0).await;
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
        let (data, call, _, mut rx) = queue_of(1).await;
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
        let (data, call, _, _) = queue_of(0).await;
        let g = guard(&data).await;
        assert!(matches!(
            repeat_on(&g, &call, Some(true)).await,
            Err(OpRefused::NothingPlaying)
        ));
    }

    #[tokio::test]
    async fn volume_reports_the_real_old_value() {
        use crack_guild::{operations::GuildSettingsOperations, settings::GuildSettings};
        let (data, _, _, _) = queue_of(0).await;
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
        let (data, _, _, _) = queue_of(0).await;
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
        let (data, call, _, mut rx) = queue_of(1).await;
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
        let (data, call, _, _) = queue_of(0).await;
        let g = guard(&data).await;
        assert!(matches!(
            seek_on(g, &call, Duration::from_secs(5), SEEK_TIMEOUT).await,
            Err(OpRefused::NothingPlaying)
        ));
    }

    /// Fails instead of hanging when a guarded wait never ends.
    const HANG_GUARD: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_seek_releases_the_lease_before_it_waits() {
        // Offline, the driver never answers the seek: the wait runs out.
        let (data, call, _, _) = queue_of(1).await;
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
    async fn the_repeat_toggle_times_out_instead_of_hanging() {
        // Offline, `get_info` never answers; the toggle must give up on its own.
        let (data, call, _, mut rx) = queue_of(1).await;
        let g = guard(&data).await;
        let got = timeout(HANG_GUARD, repeat_on(&g, &call, None))
            .await
            .expect("the repeat toggle hung under the lease");
        assert!(
            matches!(got, Err(OpRefused::Failed(Failure::Loop))),
            "{:?}",
            got.as_ref().err()
        );
        assert!(recorded(&mut rx).is_empty());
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
