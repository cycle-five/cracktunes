use crate::{
    errors::CrackedError,
    guild::operations::GuildSettingsOperations,
    music::{
        audit::{Actor, BotReason},
        queue::play_clip_beside_queue,
        PlaybackOwner,
    },
    Data, Error,
};
use crack_music::music::{
    playing::{PlayingTrack, TrackListener},
    view::{EndKind, Ending, SignalKind, TrackSignal, Watch},
};
use reqwest::header::{HeaderName, HeaderValue};
use serenity::{all::GuildId, async_trait};
use songbird::{
    constants::{AUDIO_FRAME_RATE, SAMPLE_RATE_RAW, TIMESTEP_LENGTH},
    input::{metadata::YoutubeDlOutput, Input, RawAdapter},
};
use std::{
    fmt::Write as _,
    io::Cursor,
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{mpsc, watch},
    time,
};
use url::Url;

const PREPARE_TIMEOUT: Duration = Duration::from_secs(30);
const PLAYBACK_GRACE: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CLIP_DURATION: Duration = Duration::from_secs(30);
const SAMPLE_RATE: u32 = SAMPLE_RATE_RAW as u32;
const CHANNELS: u32 = 2;
const BYTES_PER_SAMPLE: usize = std::mem::size_of::<f32>() * CHANNELS as usize;
const BYTES_PER_FRAME: usize = SAMPLE_RATE_RAW / AUDIO_FRAME_RATE * BYTES_PER_SAMPLE;

/// Passes the clip's end (or failure) to the round waiting on it.
struct ForwardEnd(mpsc::Sender<Ending>);

#[async_trait]
impl TrackListener for ForwardEnd {
    async fn signal(&self, signal: &TrackSignal) -> Watch {
        if let TrackSignal::Ended(ending) | TrackSignal::Errored(ending) = signal {
            let _ = self.0.try_send(ending.clone());
        }
        Watch::Cancel
    }
}

/// The clip, stopped when the round lets go of it however it ends.
struct ActiveClip(PlayingTrack);

impl ActiveClip {
    #[expect(
        clippy::disallowed_methods,
        reason = "a game ending its own clip: it is mixed over the queue, not in it, so this is no skip"
    )]
    fn stop(&self) {
        // It may have ended already: that is no error.
        let _ = self.0.stop();
    }
}

impl Drop for ActiveClip {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Play `youtube_url` from `start` to `cutoff` in the guild's voice channel,
/// beside the (empty) queue. `Ok(false)`: the game was cancelled.
pub(super) async fn play_clip(
    data: &Data,
    guild: GuildId,
    youtube_url: &str,
    start: Duration,
    cutoff: Duration,
    cancelled: &mut watch::Receiver<bool>,
) -> Result<bool, Error> {
    let length = cutoff
        .checked_sub(start)
        .filter(|length| (TIMESTEP_LENGTH..=MAX_CLIP_DURATION).contains(length))
        .ok_or(CrackedError::Other("Invalid audio clip range."))?;
    let source = tokio::select! {
        biased;
        _ = cancelled.wait_for(|flag| *flag) => return Ok(false),
        result = time::timeout(PREPARE_TIMEOUT, prepare_clip(data, youtube_url, start, length)) => result??,
    };
    let (volume, _) = data.get_volume(guild).await;
    let (send, mut end) = mpsc::channel(1);

    let track = {
        // Held only for the hand-over: no music command can queue meanwhile.
        let _guard = data
            .lock_queue(
                guild,
                PlaybackOwner::FinishLyrics,
                Actor::bot(BotReason::Game),
            )
            .await?;
        if *cancelled.borrow() {
            return Ok(false);
        }
        let voice = data.voices.of(guild);
        if voice.channel().await.is_none() {
            return Err(CrackedError::NotConnected.into());
        }
        if !data.queue(guild).is_empty() {
            return Err(
                CrackedError::Other("The music queue must be empty to play a clip.").into(),
            );
        }
        let playing = play_clip_beside_queue(
            &voice,
            source,
            volume,
            &[SignalKind::Ended, SignalKind::Errored],
            Arc::new(ForwardEnd(send)),
        )
        .await
        .map_err(|gone| format!("The clip couldn't start: {gone}"))?;
        ActiveClip(playing)
    };

    let finished = tokio::select! {
        biased;
        _ = cancelled.wait_for(|flag| *flag) => None,
        result = time::timeout(length + PLAYBACK_GRACE, end.recv()) => Some(result),
    };
    let Some(finished) = finished else {
        stop_and_wait(&track, &mut end).await;
        return Ok(false);
    };

    match finished {
        Ok(Some(ending)) => match ending.kind {
            EndKind::Finished if ending.play_time + TIMESTEP_LENGTH >= length => Ok(true),
            EndKind::Failed { error, .. } => {
                Err(format!("The audio clip could not play: {error}").into())
            },
            _ => Err(CrackedError::Other("The audio clip ended before its cutoff.").into()),
        },
        Ok(None) => Err(CrackedError::Other("The audio clip stopped without confirmation.").into()),
        Err(elapsed) => {
            stop_and_wait(&track, &mut end).await;
            Err(elapsed.into())
        },
    }
}

async fn stop_and_wait(track: &ActiveClip, end: &mut mpsc::Receiver<Ending>) {
    track.stop();
    let _ = time::timeout(STOP_TIMEOUT, end.recv()).await;
}

async fn prepare_clip(
    data: &Data,
    youtube_url: &str,
    start: Duration,
    length: Duration,
) -> Result<Input, Error> {
    // The short voice cues benefit from a small, seekable audio stream.
    let mut args = crack_types::http::ytdl_args_for(&Url::parse(youtube_url)?);
    args.extend(["--format-sort".into(), "aext:m4a,+abr".into()]);
    let mut ytdl =
        crack_types::ytdl_for_url(data.http_client.clone(), youtube_url)?.user_args(args);
    let media = ytdl
        .query(1)
        .await?
        .into_iter()
        .next()
        .ok_or(CrackedError::Other("No audio source for the clip."))?;
    let url = Url::parse(&media.url)?;
    if url.scheme() != "https"
        || !url
            .host_str()
            .is_some_and(|host| host.ends_with(".googlevideo.com"))
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(CrackedError::UrlNotAllowed.into());
    }

    // Only samples inside the excerpt ever reach Songbird. A playback timer
    // could otherwise spill the following words if the event task runs late.
    if let Some(wait) = media.time_until_available(SystemTime::now()) {
        time::sleep(wait).await;
    }
    let pcm = trim_audio(&media, &url, start, length).await?;
    Ok(RawAdapter::new(Cursor::new(pcm), SAMPLE_RATE, CHANNELS).into())
}

async fn trim_audio(
    media: &YoutubeDlOutput,
    url: &Url,
    start: Duration,
    length: Duration,
) -> Result<Vec<u8>, Error> {
    let samples = (length.as_nanos() * u128::from(SAMPLE_RATE) / 1_000_000_000) as usize;
    let limit = samples * BYTES_PER_SAMPLE;
    let mut command = Command::new("ffmpeg");
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args(["-nostdin", "-loglevel", "error", "-xerror"])
        .args(["-protocol_whitelist", "https,tls,tcp"])
        .arg("-ss")
        .arg(ffmpeg_time(start));
    let headers = stream_headers(media)?;
    if !headers.is_empty() {
        command.arg("-headers").arg(headers);
    }
    let mut process = command
        .arg("-i")
        .arg(url.as_str())
        .arg("-t")
        .arg(ffmpeg_time(length))
        .args(["-map", "0:a:0", "-ac", "2", "-af"])
        .arg(format!(
            "aresample={SAMPLE_RATE},atrim=end_sample={samples}"
        ))
        .args(["-c:a", "pcm_f32le", "-f", "f32le", "pipe:1"])
        .spawn()?;
    let stdout = process.stdout.take().expect("piped FFmpeg stdout");
    let mut pcm = Vec::with_capacity(limit);
    stdout.take(limit as u64 + 1).read_to_end(&mut pcm).await?;
    if pcm.len() > limit {
        return Err(CrackedError::Other("FFmpeg returned audio beyond the cutoff.").into());
    }
    let status = process.wait().await?;
    if !status.success() {
        return Err(format!("FFmpeg could not prepare the audio clip ({status}).").into());
    }
    if pcm.is_empty() || pcm.len() + BYTES_PER_FRAME < limit || pcm.len() % BYTES_PER_SAMPLE != 0 {
        return Err(CrackedError::Other("FFmpeg returned an incomplete audio clip.").into());
    }

    // Complete the last Songbird frame with silence if the cutoff falls inside it.
    pcm.resize(limit.next_multiple_of(BYTES_PER_FRAME), 0);
    Ok(pcm)
}

fn ffmpeg_time(time: Duration) -> String {
    format!("{}.{:06}", time.as_secs(), time.subsec_micros())
}

fn stream_headers(media: &YoutubeDlOutput) -> Result<String, Error> {
    let mut headers = String::new();
    for (key, value) in media.http_headers.iter().flatten() {
        let key = HeaderName::from_bytes(key.as_bytes())?;
        if matches!(
            key.as_str(),
            "accept" | "accept-language" | "origin" | "referer" | "sec-fetch-mode" | "user-agent"
        ) {
            let value = HeaderValue::from_str(value)?;
            write!(headers, "{key}: {}\r\n", value.to_str()?)?;
        }
    }
    Ok(headers)
}
