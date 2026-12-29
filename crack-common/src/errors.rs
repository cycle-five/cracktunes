use crate::messages::{
    EMPTY_SEARCH_RESULT, FAIL_ANOTHER_CHANNEL, FAIL_AUDIO_SOURCE,
    FAIL_AUDIO_STREAM_RUSTY_YTDL_METADATA, FAIL_AUTHOR_DISCONNECTED, FAIL_AUTHOR_NOT_FOUND,
    FAIL_EMPTY_VECTOR, FAIL_GP_ALREADY_RUNNING, FAIL_GP_ALREADY_VOTED, FAIL_GP_ALREADY_VOTED_FULL,
    FAIL_GP_NOT_A_GAME_PLAYER, FAIL_GP_NOT_A_PLAYER, FAIL_GP_NOT_CLIPS, FAIL_GP_NOT_GUESSABLE,
    FAIL_GP_NOT_HOST, FAIL_GP_NOT_IN_GAME_VC, FAIL_GP_NOT_PLAYING, FAIL_GP_NO_GAME,
    FAIL_GP_OWNS_PLAYBACK, FAIL_GP_OWN_SONG, FAIL_GP_OWN_SONG_FULL, FAIL_GP_STALE_ROUND,
    FAIL_GP_TOO_MANY, FAIL_GP_WINDOW_CLOSED, FAIL_INSERT, FAIL_INVALID_PERMS,
    FAIL_INVALID_PLAYLIST, FAIL_INVALID_TOPGG_TOKEN, FAIL_MISSING_TEXT_PERMS,
    FAIL_MISSING_VOICE_PERMS, FAIL_NOTHING_PLAYING, FAIL_NOT_IMPLEMENTED, FAIL_NO_QUERY_PROVIDED,
    FAIL_NO_SONGBIRD, FAIL_NO_VIRUSTOTAL_API_KEY, FAIL_NO_VOICE_CONNECTION, FAIL_PARSE_TIME,
    FAIL_PLAYLIST_FETCH, FAIL_RESUME, FAIL_TO_SET_CHANNEL_SIZE, FAIL_URL_NOT_ALLOWED,
    FAIL_WRONG_CHANNEL, GUILD_ONLY, LYRA_LISTING_UNREADABLE_PREFIX, LYRA_LISTING_UNREADABLE_SUFFIX,
    MISSING_PERMS_FIX, NOT_IN_MUSIC_CHANNEL, NO_CHANNEL_ID, NO_DATABASE_POOL, NO_GUILD_CACHED,
    NO_GUILD_ID, NO_GUILD_SETTINGS, NO_METADATA, NO_PLAY_LOGGED, NO_SUMMON_CHANNEL,
    NO_USER_AUTOPLAY, QUEUE_IS_EMPTY, QUEUE_LOCKED_PREFIX, QUEUE_LOCKED_SUFFIX,
    QUEUE_LOCKED_UNNAMED, ROLE_NOT_FOUND, SPOTIFY_AUTH_FAILED, UNAUTHORIZED_USER,
};
use std::borrow::Cow;
pub use std::error::Error as StdError;
pub type Error = Box<dyn StdError + Send + Sync>;

use audiopus::error::Error as AudiopusError;
use crack_types::TrackResolveError;
use rspotify::ClientError as RSpotifyClientError;
use rusty_ytdl::VideoError;
use serenity::all::{self as serenity, GenericChannelId, GuildId, Mentionable};
use serenity::model::mention::Mention;
use serenity::Error as SerenityError;
use songbird::error::JoinError;
use songbird::input::AudioStreamError;
use songbird::input::AuxMetadataError;
use songbird::tracks::ControlError;
use std::fmt::{self};
use std::fmt::{Debug, Display};
use std::process::ExitStatus;
use tokio::time::error::Elapsed;

/// Which tier a missing permission belongs to. The two are reported
/// differently because they mean different things: a `Voice` refusal stopped
/// the command, a `Text` one only limited what it could say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermScope {
    Text,
    Voice,
}

/// A common error enum returned by most of the crate's functions within a [`Result`].
#[derive(Debug)]
pub enum CrackedError {
    AlreadyConnected(Mention),
    AudioStream(AudioStreamError),
    AudioStreamRustyYtdlMetadata,
    AuxMetadataError(AuxMetadataError),
    AuthorDisconnected(Mention),
    AuthorNotFound,
    Anyhow(anyhow::Error),
    CommandFailed(&'static str, ExitStatus, Cow<'static, str>),
    CommandNotFound(Cow<'static, str>),
    Control(ControlError),
    DurationParseError(&'static str, &'static str),
    EmptySearchResult,
    EmptyVector(&'static str),
    FailedResume,
    FailedToInsert,
    FailedToSetChannelSize(&'static str, GenericChannelId, u32, Error),
    GuildOnly,
    JoinChannelError(JoinError),
    InvalidIP(&'static str),
    InvalidPlaylist,
    InvalidTopGGToken,
    InvalidPermissions,
    MissingBotPermissions {
        scope: PermScope,
        channel: GenericChannelId,
        missing: serenity::Permissions,
    },
    IO(std::io::Error),
    LogChannelWarning(&'static str, GuildId),
    NotInRange(&'static str, isize, isize, isize),
    NotInMusicChannel(GenericChannelId),
    NotConnected,
    NoChannelId,
    /// `/summonchannel` was run without naming a channel.
    NoSummonChannel,
    NotImplemented,
    NoTrackName,
    InvalidId(crack_types::discord::IdError),
    NoDatabasePool,
    NoGuildCached,
    NoGuildId,
    NoGuildForChannelId(GenericChannelId),
    NoGuildSettings,
    NoLogChannel,
    NoMetadata,
    NoPlayLogged,
    NoUserAutoplay,
    NothingPlaying,
    NoSongbird,
    NoVirusTotalApiKey,
    NoQuery,
    Other(&'static str),
    PlayListFail,
    ParseTimeFail,
    PoisonError(Error),
    Poise(Error),
    QueueEmpty,
    /// The track is part of a locked image. `owner`: whose, by name.
    QueueLocked {
        owner: Option<String>,
    },
    Reqwest(reqwest::Error),
    RoleNotFound(serenity::RoleId),
    RSpotify(RSpotifyClientError),
    RSpotifyLockError(&'static str),
    SQLX(sqlx::Error),
    Serde(serde_json::Error),
    Songbird(Error),
    Serenity(SerenityError),
    SpotifyAuth,
    TrackResolveError(crack_types::TrackResolveError),
    TrackFail(Error),
    UrlParse(url::ParseError),
    UrlNotAllowed,
    UnauthorizedUser,
    UnimplementedEvent(GenericChannelId, &'static str),
    VideoError(VideoError),
    WrongVoiceChannel,
    // Guilty pleasure game (`commands::music::gp`).
    GameAlreadyRunning,
    NoGameInProgress,
    GameNotPlaying,
    GameInProgress,
    NotGameHost,
    NotInGameVoiceChannel,
    TooManyPlayers(usize),
    /// A Lyra album or playlist whose songs cannot be read. `name` and
    /// `detail` are third-party text, already clipped and escaped.
    LyraListingUnreadable {
        name: String,
        detail: String,
    },
    StaleRound,
    NotAPlayer,
    WindowClosed,
    CannotLikeOwnSong,
    NotGuessable,
    AlreadyVotedSkip,
    NotAGamePlayer,
    AlreadyVotedFull,
    CannotVoteOwnSongFull,
    NotPlayingClips,
}

/// `CrackedError` implements the [`Debug`] and [`Display`] traits
/// meaning it implements the [`std::error::Error`] trait.
/// This just makes it explicit.
impl std::error::Error for CrackedError {}

/// `CrackedError` implements the [`Send`] trait.
unsafe impl Send for CrackedError {}

/// `CrackedError` implements the [`Sync`] trait.
unsafe impl Sync for CrackedError {}

/// Implementation of the [`Display`] trait for the [`CrackedError`] enum.
/// Errors are formatted with this and then sent as responses to the interaction.
impl Display for CrackedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AudioStream(err) => write_audio_stream(f, err),
            Self::AudioStreamRustyYtdlMetadata => {
                f.write_str(FAIL_AUDIO_STREAM_RUSTY_YTDL_METADATA)
            },
            Self::AuxMetadataError(err) => write_aux_metadata(f, err),
            Self::AuthorDisconnected(mention) => {
                f.write_fmt(format_args!("{} {}", FAIL_AUTHOR_DISCONNECTED, mention))
            },
            Self::AuthorNotFound => f.write_str(FAIL_AUTHOR_NOT_FOUND),
            Self::AlreadyConnected(mention) => {
                f.write_fmt(format_args!("{} {}", FAIL_ANOTHER_CHANNEL, mention))
            },
            Self::Anyhow(err) => f.write_str(&format!("{err}")),
            // 🔒 The captured output stays in `Debug` (the logs) and out of
            // `Display` (the channel): see `write_audio_stream`.
            Self::CommandFailed(program, status, _output) => f.write_str(&format!(
                "Command `{program}` failed with status `{status}`"
            )),
            Self::CommandNotFound(command) => {
                f.write_fmt(format_args!("Command does not exist: {}", command))
            },
            Self::Control(err) => f.write_str(&format!("{err}")),
            Self::DurationParseError(d, u) => {
                f.write_str(&format!("Failed to parse duration `{d}` and `{u}`",))
            },
            Self::EmptySearchResult => f.write_str(EMPTY_SEARCH_RESULT),
            Self::EmptyVector(msg) => f.write_str(&format!("{} {}", FAIL_EMPTY_VECTOR, msg)),
            Self::FailedResume => f.write_str(FAIL_RESUME),
            Self::FailedToInsert => f.write_str(FAIL_INSERT),
            Self::FailedToSetChannelSize(name, id, size, err) => f.write_str(&format!(
                "{FAIL_TO_SET_CHANNEL_SIZE} {name}, {id}, {size}\n{err}"
            )),
            Self::GuildOnly => f.write_str(GUILD_ONLY),
            Self::IO(err) => f.write_str(&format!("{err}")),
            Self::InvalidIP(ip) => f.write_str(&format!("Invalid ip {}", ip)),
            Self::InvalidPlaylist => f.write_str(FAIL_INVALID_PLAYLIST),
            Self::InvalidTopGGToken => f.write_str(FAIL_INVALID_TOPGG_TOKEN),
            Self::InvalidPermissions => f.write_str(FAIL_INVALID_PERMS),
            Self::MissingBotPermissions {
                scope,
                channel,
                missing,
            } => {
                let lead = match scope {
                    PermScope::Voice => FAIL_MISSING_VOICE_PERMS,
                    PermScope::Text => FAIL_MISSING_TEXT_PERMS,
                };
                // `missing` renders as permission names via serenity's own
                // Display: two permissions render as "A and B", three or more
                // as "A, B and C" -- comma-separated, with no Oxford comma
                // before the final "and". Either way we name all of them
                // without any joining logic here.
                f.write_fmt(format_args!(
                    "{} {} — I'm missing **{}** there.\n\n{}",
                    lead,
                    channel.mention(),
                    missing,
                    MISSING_PERMS_FIX
                ))
            },
            Self::JoinChannelError(err) => f.write_str(&format!("{err}")),
            Self::LogChannelWarning(event_name, guild_id) => f.write_str(&format!(
                "No log channel set for {event_name} in {guild_id}",
            )),
            Self::NotInRange(param, value, lower, upper) => f.write_str(&format!(
                "`{param}` should be between {lower} and {upper} but was {value}"
            )),
            Self::NotInMusicChannel(channel_id) => f.write_str(&format!(
                "{} {}",
                NOT_IN_MUSIC_CHANNEL,
                channel_id.mention()
            )),
            Self::NoChannelId => f.write_str(NO_CHANNEL_ID),
            Self::NoSummonChannel => f.write_str(NO_SUMMON_CHANNEL),
            Self::NotConnected => f.write_str(FAIL_NO_VOICE_CONNECTION),
            Self::NotImplemented => f.write_str(FAIL_NOT_IMPLEMENTED),
            Self::NoTrackName => f.write_str("No track name"),
            Self::InvalidId(err) => write!(f, "invalid stored id: {err}"),
            Self::NoDatabasePool => f.write_str(NO_DATABASE_POOL),
            Self::NoGuildCached => f.write_str(NO_GUILD_CACHED),
            Self::NoGuildId => f.write_str(NO_GUILD_ID),
            Self::NoGuildForChannelId(channel_id) => {
                f.write_fmt(format_args!("No guild for channel id {}", channel_id))
            },
            Self::NoGuildSettings => f.write_str(NO_GUILD_SETTINGS),
            Self::NoLogChannel => f.write_str("No log channel"),
            Self::NoMetadata => f.write_str(NO_METADATA),
            Self::NoPlayLogged => f.write_str(NO_PLAY_LOGGED),
            Self::NoUserAutoplay => f.write_str(NO_USER_AUTOPLAY),
            Self::NothingPlaying => f.write_str(FAIL_NOTHING_PLAYING),
            Self::NoSongbird => f.write_str(FAIL_NO_SONGBIRD),
            Self::NoVirusTotalApiKey => f.write_str(FAIL_NO_VIRUSTOTAL_API_KEY),
            Self::NoQuery => f.write_str(FAIL_NO_QUERY_PROVIDED),
            Self::Other(msg) => f.write_str(msg),

            Self::PlayListFail => f.write_str(FAIL_PLAYLIST_FETCH),
            Self::ParseTimeFail => f.write_str(FAIL_PARSE_TIME),
            Self::Poise(err) => write_boxed(f, err.as_ref()),
            Self::PoisonError(err) => f.write_str(&format!("{err}")),
            Self::QueueEmpty => f.write_str(QUEUE_IS_EMPTY),
            Self::QueueLocked { owner: Some(name) } => f.write_fmt(format_args!(
                "{QUEUE_LOCKED_PREFIX}**{}**{QUEUE_LOCKED_SUFFIX}",
                crate::format::escape(name)
            )),
            Self::QueueLocked { owner: None } => f.write_str(QUEUE_LOCKED_UNNAMED),
            Self::Reqwest(err) => f.write_str(&format!("{err}")),
            //Self::ReqwestOld(err) => f.write_str(&format!("{err}")),
            Self::RoleNotFound(role_id) => {
                f.write_fmt(format_args!("{} {}", ROLE_NOT_FOUND, role_id))
            },
            Self::RSpotify(err) => f.write_str(&format!("{err}")),
            Self::RSpotifyLockError(_) => todo!(),
            Self::Serde(err) => f.write_str(&format!("{err}")),
            // Self::SerdeStream(err) => f.write_str(&format!("{err}")),
            Self::Songbird(err) => write_boxed(f, err.as_ref()),
            Self::Serenity(err) => f.write_str(&format!("{err}")),
            Self::SpotifyAuth => f.write_str(SPOTIFY_AUTH_FAILED),
            Self::SQLX(err) => f.write_str(&format!("{err}")),
            Self::TrackResolveError(err) => f.write_str(&format!("{err}")),
            Self::TrackFail(err) => write_boxed(f, err.as_ref()),
            Self::UnauthorizedUser => f.write_str(UNAUTHORIZED_USER),
            Self::UrlParse(err) => f.write_str(&format!("{err}")),
            Self::UrlNotAllowed => f.write_str(FAIL_URL_NOT_ALLOWED),
            Self::UnimplementedEvent(channel, value) => f.write_str(&format!(
                "Unimplemented event {value} for channel {channel}",
            )),
            Self::VideoError(err) => f.write_str(&format!("{err}")),
            Self::WrongVoiceChannel => f.write_str(FAIL_WRONG_CHANNEL),
            Self::GameAlreadyRunning => f.write_str(FAIL_GP_ALREADY_RUNNING),
            Self::NoGameInProgress => f.write_str(FAIL_GP_NO_GAME),
            Self::GameNotPlaying => f.write_str(FAIL_GP_NOT_PLAYING),
            Self::GameInProgress => f.write_str(FAIL_GP_OWNS_PLAYBACK),
            Self::NotGameHost => f.write_str(FAIL_GP_NOT_HOST),
            Self::NotInGameVoiceChannel => f.write_str(FAIL_GP_NOT_IN_GAME_VC),
            Self::TooManyPlayers(max) => f.write_fmt(format_args!("{} {}", FAIL_GP_TOO_MANY, max)),
            Self::LyraListingUnreadable { name, detail } if detail.is_empty() => f.write_fmt(
                format_args!("{LYRA_LISTING_UNREADABLE_PREFIX} {name} {LYRA_LISTING_UNREADABLE_SUFFIX}"),
            ),
            Self::LyraListingUnreadable { name, detail } => f.write_fmt(format_args!(
                "{LYRA_LISTING_UNREADABLE_PREFIX} {name} ({detail}) {LYRA_LISTING_UNREADABLE_SUFFIX}"
            )),
            Self::StaleRound => f.write_str(FAIL_GP_STALE_ROUND),
            Self::NotAPlayer => f.write_str(FAIL_GP_NOT_A_PLAYER),
            Self::WindowClosed => f.write_str(FAIL_GP_WINDOW_CLOSED),
            Self::CannotLikeOwnSong => f.write_str(FAIL_GP_OWN_SONG),
            Self::NotGuessable => f.write_str(FAIL_GP_NOT_GUESSABLE),
            Self::AlreadyVotedSkip => f.write_str(FAIL_GP_ALREADY_VOTED),
            Self::NotAGamePlayer => f.write_str(FAIL_GP_NOT_A_GAME_PLAYER),
            Self::AlreadyVotedFull => f.write_str(FAIL_GP_ALREADY_VOTED_FULL),
            Self::CannotVoteOwnSongFull => f.write_str(FAIL_GP_OWN_SONG_FULL),
            Self::NotPlayingClips => f.write_str(FAIL_GP_NOT_CLIPS),
        }
    }
}

/// 🔒 Writes an [`AudioStreamError`] for a user to read.
///
/// songbird's yt-dlp source puts the child's entire stderr into
/// `AudioStreamError::Fail`, and yt-dlp repeats back whatever it was fed. A
/// `/optplay` whose playlist id was `--batch-file=/proc/self/environ` made
/// yt-dlp read the bot's environment and complain about every line of it, and
/// this `Display` used to post that complaint -- `DISCORD_TOKEN` included -- to
/// the channel. The id is validated now (`crack_types::canonical_youtube_playlist_url`),
/// but no subprocess output reaches Discord either way: it is logged, and the
/// user gets [`FAIL_AUDIO_SOURCE`].
///
/// A [`CrackedError`] we boxed into `Fail` ourselves (`From<CrackedError> for
/// AudioStreamError`) is still shown, since its text is ours.
fn write_audio_stream(f: &mut fmt::Formatter<'_>, err: &AudioStreamError) -> fmt::Result {
    match err {
        AudioStreamError::Fail(inner) => match inner.downcast_ref::<CrackedError>() {
            Some(ours) => Display::fmt(ours, f),
            None => {
                tracing::error!("audio source failed: {inner}");
                f.write_str(FAIL_AUDIO_SOURCE)
            },
        },
        // `RetryIn` and `Unsupported` carry no text of their own.
        _ => f.write_str(&format!("{err}")),
    }
}

/// [`write_audio_stream`] for the error songbird's `aux_metadata` wraps it in.
fn write_aux_metadata(f: &mut fmt::Formatter<'_>, err: &AuxMetadataError) -> fmt::Result {
    match err {
        AuxMetadataError::Retrieve(inner) => write_audio_stream(f, inner),
        _ => f.write_str(&format!("{err}")),
    }
}

/// Writes a boxed error for a user to read. A songbird source error that
/// travelled through `?` into a plain [`Error`] would otherwise skip
/// [`write_audio_stream`] and print its stderr after all.
fn write_boxed(
    f: &mut fmt::Formatter<'_>,
    err: &(dyn StdError + Send + Sync + 'static),
) -> fmt::Result {
    if let Some(e) = err.downcast_ref::<AudioStreamError>() {
        write_audio_stream(f, e)
    } else if let Some(e) = err.downcast_ref::<AuxMetadataError>() {
        write_aux_metadata(f, e)
    } else if let Some(e) = err.downcast_ref::<CrackedError>() {
        Display::fmt(e, f)
    } else {
        f.write_str(&format!("{err}"))
    }
}

/// Implementation of the [`PartialEq`] trait for the [`CrackedError`] enum.
/// For some enum variants, values are considered equal when their inner values
/// are equal and for others when they are of the same type.
impl PartialEq for CrackedError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Other(l0), Self::Other(r0)) => l0 == r0,
            (Self::QueueLocked { owner: l0 }, Self::QueueLocked { owner: r0 }) => l0 == r0,
            (Self::NotInRange(l0, l1, l2, l3), Self::NotInRange(r0, r1, r2, r3)) => {
                l0 == r0 && l1 == r1 && l2 == r2 && l3 == r3
            },
            (Self::AuthorDisconnected(l0), Self::AuthorDisconnected(r0)) => {
                l0.to_string() == r0.to_string()
            },
            (Self::AlreadyConnected(l0), Self::AlreadyConnected(r0)) => {
                l0.to_string() == r0.to_string()
            },
            (Self::Serenity(l0), Self::Serenity(r0)) => format!("{l0:?}") == format!("{r0:?}"),
            _ => core::mem::discriminant(self) == core::mem::discriminant(other),
        }
    }
}

/// Provides an implementation to convert a [`TrackResovleError`] to a [`CrackedError`].
impl From<TrackResolveError> for CrackedError {
    fn from(err: TrackResolveError) -> Self {
        Self::TrackResolveError(err)
    }
}

/// Provides an implementation to convert a [`ControlError`] to a [`CrackedError`].
impl From<ControlError> for CrackedError {
    fn from(err: ControlError) -> Self {
        Self::Control(err)
    }
}

/// Provides an implementation to convert a [`anyhow::Error`] to a [`CrackedError`].
impl From<anyhow::Error> for CrackedError {
    fn from(err: anyhow::Error) -> Self {
        Self::Anyhow(err)
    }
}

/// Provides an implementation to convert a [`VideoError`] to a [`CrackedError`].
impl From<VideoError> for CrackedError {
    fn from(err: VideoError) -> Self {
        Self::VideoError(err)
    }
}

/// Provides an implementation to convert a [`AudioStreamError`] to a [`CrackedError`].
impl From<AudioStreamError> for CrackedError {
    fn from(err: AudioStreamError) -> Self {
        Self::AudioStream(err)
    }
}

/// Provides an implementation to convert a [`AudioStreamError`] to a [`CrackedError`].
impl From<CrackedError> for AudioStreamError {
    fn from(x: CrackedError) -> Self {
        AudioStreamError::Fail(Box::new(x))
    }
}

/// Provides an implementation to convert a [`sqlx::Error`] to a [`CrackedError`].
impl From<sqlx::Error> for CrackedError {
    fn from(err: sqlx::Error) -> Self {
        Self::SQLX(err)
    }
}

/// Provides an implementation to convert a [`AudiopusError`] to a [`CrackedError`].
impl From<AudiopusError> for CrackedError {
    fn from(err: AudiopusError) -> Self {
        Self::Poise(Box::new(err))
    }
}

/// Provides an implementation to convert a [`Error`] to a [`CrackedError`].
impl From<Error> for CrackedError {
    fn from(err: Error) -> Self {
        CrackedError::Poise(err)
    }
}

// /// Provides an implementation to convert a [`serde_stream::Error`] to a [`CrackedError`].
// impl From<serde_stream::Error> for CrackedError {
//     fn from(err: serde_stream::Error) -> Self {
//         CrackedError::SerdeStream(err)
//     }
// }

/// Provides an implementation to convert a [`std::io::Error`] to a [`CrackedError`].
impl From<std::io::Error> for CrackedError {
    fn from(err: std::io::Error) -> Self {
        Self::IO(err)
    }
}

/// Provides an implementation to convert a [`serde_json::Error`] to a [`CrackedError`].
impl From<serde_json::Error> for CrackedError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serde(err)
    }
}

/// Provides an implementation to convert a [`SerenityError`] to a [`CrackedError`].
impl From<SerenityError> for CrackedError {
    fn from(err: SerenityError) -> Self {
        Self::Serenity(err)
    }
}

impl From<CrackedError> for SerenityError {
    fn from(_x: CrackedError) -> Self {
        SerenityError::Io(std::io::Error::other("CrackedError"))
    }
}

/// Provides an implementation to convert a [`reqwest::Error`] to a [`CrackedError`].
impl From<reqwest::Error> for CrackedError {
    fn from(err: reqwest::Error) -> Self {
        Self::Reqwest(err)
    }
}

// /// Provides an implementation to convert a [`reqwest::Error`] to a [`CrackedError`].
// impl From<reqwest_old::Error> for CrackedError {
//     fn from(err: reqwest_old::Error) -> Self {
//         Self::ReqwestOld(err)
//     }
// }

/// Provides an implementation to convert a [`url::ParseError`] to a [`CrackedError`].
impl From<url::ParseError> for CrackedError {
    fn from(err: url::ParseError) -> Self {
        Self::UrlParse(err)
    }
}

/// A string `crack_types::ytdl_for_url` would not hand to yt-dlp as a link.
impl From<crack_types::NotAYtdlUrl> for CrackedError {
    fn from(_: crack_types::NotAYtdlUrl) -> Self {
        Self::UrlNotAllowed
    }
}

/// Provides an implementation to convert a rspotify [`RSpotifyClientError`] to a [`CrackedError`].
impl From<RSpotifyClientError> for CrackedError {
    fn from(err: RSpotifyClientError) -> CrackedError {
        CrackedError::RSpotify(err)
    }
}

/// Provides an implementation to convert a [`Elapsed`] to a [`CrackedError`].
impl From<Elapsed> for CrackedError {
    fn from(_err: Elapsed) -> Self {
        CrackedError::Other("Timeout")
    }
}

/// Provides an implementation to convert a [`JsonError`] to a [`CrackedError`].
impl From<JoinError> for CrackedError {
    fn from(err: JoinError) -> Self {
        CrackedError::JoinChannelError(err)
    }
}

/// Provides an implementation to convert a [`AuxMetadataError`] to a [`CrackedError`].
impl From<AuxMetadataError> for CrackedError {
    fn from(err: AuxMetadataError) -> Self {
        CrackedError::AuxMetadataError(err)
    }
}

/// Types that implement this trait can be tested as true or false and also provide
/// a way of unpacking themselves.
pub trait Verifiable<T> {
    fn to_bool(&self) -> bool;
    fn unpack(self) -> T;
}

impl Verifiable<bool> for bool {
    fn to_bool(&self) -> bool {
        *self
    }

    fn unpack(self) -> bool {
        self
    }
}

impl<T> Verifiable<T> for Option<T> {
    fn to_bool(&self) -> bool {
        self.is_some()
    }

    fn unpack(self) -> T {
        self.unwrap()
    }
}

impl<T, E> Verifiable<T> for Result<T, E>
where
    E: Debug,
{
    fn to_bool(&self) -> bool {
        self.is_ok()
    }

    fn unpack(self) -> T {
        self.unwrap()
    }
}

/// Verifies if a value is true (or equivalent).
/// Returns an [`Err`] with the given error or the value wrapped in [`Ok`].
pub fn verify<K, T: Verifiable<K>>(verifiable: T, err: CrackedError) -> Result<K, CrackedError> {
    if verifiable.to_bool() {
        Ok(verifiable.unpack())
    } else {
        Err(err)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::io::Error as StdError;

    #[test]
    fn test_verify() {
        let ok = verify(true, CrackedError::NoGuildCached);
        assert_eq!(ok, Ok(true));

        let err = verify(false, CrackedError::NoGuildCached);
        assert_eq!(err, Err(CrackedError::NoGuildCached));

        let ok = verify(Some(1), CrackedError::NoGuildCached);
        assert_eq!(ok, Ok(1));

        let x: Option<i32> = None;
        let err = verify(x, CrackedError::NoGuildCached);
        assert_eq!(err, Err(CrackedError::NoGuildCached));

        let ok = verify(Ok::<i32, CrackedError>(1), CrackedError::NoGuildCached);
        assert_eq!(ok, Ok(1));
    }

    #[test]
    fn test_cracked_error_display() {
        let err = CrackedError::NoGuildCached;
        assert_eq!(format!("{}", err), NO_GUILD_CACHED);

        let err = CrackedError::NoGuildId;
        assert_eq!(format!("{}", err), NO_GUILD_ID);

        let err = CrackedError::NoGuildSettings;
        assert_eq!(format!("{}", err), NO_GUILD_SETTINGS);

        let err = CrackedError::NoLogChannel;
        assert_eq!(format!("{}", err), "No log channel");

        let err = CrackedError::NoUserAutoplay;
        assert_eq!(format!("{}", err), "(auto)");

        let err = CrackedError::WrongVoiceChannel;
        assert_eq!(format!("{}", err), FAIL_WRONG_CHANNEL);

        let err = CrackedError::NothingPlaying;
        assert_eq!(format!("{}", err), FAIL_NOTHING_PLAYING);

        let err = CrackedError::PlayListFail;
        assert_eq!(format!("{}", err), FAIL_PLAYLIST_FETCH);

        let err = CrackedError::ParseTimeFail;
        assert_eq!(format!("{}", err), FAIL_PARSE_TIME);

        let err_err = Error::from("test");
        let err = CrackedError::TrackFail(err_err);
        assert_eq!(format!("{}", err), "test");

        // let err = CrackedError::Serenity(SerenityError::Other("test"));
        // assert_eq!(format!("{}", err), "test");

        let err = CrackedError::SQLX(sqlx::Error::RowNotFound);
        assert_eq!(
            format!("{}", err),
            "no rows returned by a query that expected to return at least one row"
        );

        let err = CrackedError::SpotifyAuth;
        assert_eq!(format!("{}", err), SPOTIFY_AUTH_FAILED);

        // #523: a `reqwest::Error` made with no I/O. An unparseable URL fails
        // in the builder, before anything is resolved or sent. The old version
        // sent to `http://notreallol` and asserted only `if let Err` -- so a
        // resolver that answered for the name skipped the assertion entirely.
        let e = reqwest::Client::new()
            .get("not a url")
            .build()
            .expect_err("an unparseable URL cannot build a request");
        let shown = e.to_string();
        assert_eq!(format!("{}", CrackedError::Reqwest(e)), shown);

        let err = CrackedError::RSpotify(RSpotifyClientError::InvalidToken);
        assert_eq!(format!("{}", err), "Token is not valid");

        let err = CrackedError::UnauthorizedUser;
        assert_eq!(format!("{}", err), UNAUTHORIZED_USER);

        let err = CrackedError::IO(StdError::other("test"));
        assert_eq!(format!("{}", err), "test");

        let err = CrackedError::NotInRange("test", 1, 2, 3);
        assert_eq!(
            format!("{}", err),
            "`test` should be between 2 and 3 but was 1"
        );
    }

    #[test]
    fn test_gp_error_display() {
        let cases: [(CrackedError, &str); 16] = [
            (CrackedError::GameAlreadyRunning, FAIL_GP_ALREADY_RUNNING),
            (CrackedError::NoGameInProgress, FAIL_GP_NO_GAME),
            (CrackedError::GameNotPlaying, FAIL_GP_NOT_PLAYING),
            (CrackedError::GameInProgress, FAIL_GP_OWNS_PLAYBACK),
            (CrackedError::NotGameHost, FAIL_GP_NOT_HOST),
            (CrackedError::NotInGameVoiceChannel, FAIL_GP_NOT_IN_GAME_VC),
            (CrackedError::StaleRound, FAIL_GP_STALE_ROUND),
            (CrackedError::NotAPlayer, FAIL_GP_NOT_A_PLAYER),
            (CrackedError::WindowClosed, FAIL_GP_WINDOW_CLOSED),
            (CrackedError::CannotLikeOwnSong, FAIL_GP_OWN_SONG),
            (CrackedError::NotGuessable, FAIL_GP_NOT_GUESSABLE),
            (CrackedError::AlreadyVotedSkip, FAIL_GP_ALREADY_VOTED),
            (CrackedError::NotAGamePlayer, FAIL_GP_NOT_A_GAME_PLAYER),
            (CrackedError::AlreadyVotedFull, FAIL_GP_ALREADY_VOTED_FULL),
            (CrackedError::CannotVoteOwnSongFull, FAIL_GP_OWN_SONG_FULL),
            (CrackedError::NotPlayingClips, FAIL_GP_NOT_CLIPS),
        ];
        for (err, expected) in cases {
            assert_eq!(format!("{err}"), expected);
        }
        assert_eq!(
            format!("{}", CrackedError::TooManyPlayers(25)),
            format!("{} 25", FAIL_GP_TOO_MANY)
        );
        // Discriminant equality: the payload of TooManyPlayers is not compared.
        assert_eq!(
            CrackedError::TooManyPlayers(1),
            CrackedError::TooManyPlayers(2)
        );
        assert_ne!(CrackedError::StaleRound, CrackedError::NotAPlayer);
    }

    #[test]
    fn test_partial_eq() {
        let err = CrackedError::NoGuildCached;
        assert_eq!(err, CrackedError::NoGuildCached);

        let err = CrackedError::NoGuildId;
        assert_eq!(err, CrackedError::NoGuildId);

        let err = CrackedError::NoGuildForChannelId(GenericChannelId::new(1));
        assert_eq!(
            err,
            CrackedError::NoGuildForChannelId(GenericChannelId::new(1))
        );

        let err = CrackedError::NoGuildSettings;
        assert_eq!(err, CrackedError::NoGuildSettings);

        let err = CrackedError::NoLogChannel;
        assert_eq!(err, CrackedError::NoLogChannel);

        let err = CrackedError::NoUserAutoplay;
        assert_eq!(err, CrackedError::NoUserAutoplay);

        let err = CrackedError::WrongVoiceChannel;
        assert_eq!(err, CrackedError::WrongVoiceChannel);

        let err = CrackedError::NothingPlaying;
        assert_eq!(err, CrackedError::NothingPlaying);

        let err = CrackedError::PlayListFail;
        assert_eq!(err, CrackedError::PlayListFail);

        let err = CrackedError::ParseTimeFail;
        assert_eq!(err, CrackedError::ParseTimeFail);

        let err = CrackedError::PoisonError(Error::from("test"));
        assert_eq!(err, CrackedError::PoisonError(Error::from("test")));

        let err = CrackedError::TrackFail(Error::from("test"));
        assert_eq!(err, CrackedError::TrackFail(Error::from("test")));

        // let err = CrackedError::Serenity(SerenityError::Other("test"));
        // assert_eq!(err, CrackedError::Serenity(SerenityError::Other("test")));

        let err = CrackedError::SQLX(sqlx::Error::RowNotFound);
        assert_eq!(err, CrackedError::SQLX(sqlx::Error::RowNotFound));

        let err = CrackedError::SpotifyAuth;
        assert_eq!(err, CrackedError::SpotifyAuth);

        // #523: built, not sent. The two used to be separate network calls
        // that could disagree, which fell through to unwrapping a 403.
        let build_error = || {
            reqwest::Client::new()
                .get("not a url")
                .build()
                .expect_err("an unparseable URL cannot build a request")
        };
        assert_eq!(
            CrackedError::Reqwest(build_error()),
            CrackedError::Reqwest(build_error())
        );

        let err = CrackedError::RSpotify(RSpotifyClientError::InvalidToken);
        assert_eq!(
            err,
            CrackedError::RSpotify(RSpotifyClientError::InvalidToken)
        );
    }

    #[test]
    fn a_voice_refusal_names_every_missing_permission_not_just_the_first() {
        let err = CrackedError::MissingBotPermissions {
            scope: PermScope::Voice,
            channel: GenericChannelId::new(42),
            missing: serenity::Permissions::CONNECT | serenity::Permissions::SPEAK,
        };
        let rendered = format!("{err}");
        // 🪤 The bug worth guarding is reporting only the first missing
        // permission: someone grants Connect, tries again, and is refused for
        // Speak with no warning it was also missing.
        assert!(rendered.contains("Connect"), "got {rendered}");
        assert!(rendered.contains("Speak"), "got {rendered}");
        assert!(
            rendered.contains("<#42>"),
            "must name the channel: {rendered}"
        );
    }

    #[test]
    fn a_text_refusal_reads_differently_from_a_voice_one() {
        // Hold the permission constant so scope is the only variable: both
        // errors carry SPEAK, differing only in scope. If scope changes the
        // rendered output, this test fails; if it doesn't, the test passes.
        let perm = serenity::Permissions::SPEAK;
        let channel = GenericChannelId::new(1);

        let voice = format!(
            "{}",
            CrackedError::MissingBotPermissions {
                scope: PermScope::Voice,
                channel,
                missing: perm,
            }
        );
        let text = format!(
            "{}",
            CrackedError::MissingBotPermissions {
                scope: PermScope::Text,
                channel,
                missing: perm,
            }
        );

        // Assert the rendered strings differ because of scope
        assert_ne!(
            voice, text,
            "a blocking refusal and a degradation notice must not read alike"
        );

        // Assert each contains its own scope-specific lead constant
        assert!(
            voice.contains(FAIL_MISSING_VOICE_PERMS),
            "voice refusal must contain the voice lead: {voice}"
        );
        assert!(
            text.contains(FAIL_MISSING_TEXT_PERMS),
            "text refusal must contain the text lead: {text}"
        );
    }

    /// 🔒 What yt-dlp printed when its playlist id was
    /// `--batch-file=/proc/self/environ`: the environment, one "not a valid
    /// URL" per line. None of it may reach a user-facing `Display`.
    fn leaky_stream_error() -> AudioStreamError {
        AudioStreamError::Fail(
            "yt-dlp failed with non-zero status code: ERROR: [generic] \
             'DISCORD_TOKEN=leaked' is not a valid URL"
                .into(),
        )
    }

    #[test]
    fn subprocess_stderr_never_reaches_display() {
        let shown = [
            CrackedError::AudioStream(leaky_stream_error()).to_string(),
            CrackedError::AuxMetadataError(AuxMetadataError::Retrieve(leaky_stream_error()))
                .to_string(),
            CrackedError::Poise(Box::new(leaky_stream_error())).to_string(),
            CrackedError::Poise(Box::new(AuxMetadataError::Retrieve(leaky_stream_error())))
                .to_string(),
            CrackedError::Poise(Box::new(CrackedError::AudioStream(leaky_stream_error())))
                .to_string(),
            CrackedError::TrackFail(Box::new(leaky_stream_error())).to_string(),
        ];
        for text in shown {
            assert!(!text.contains("leaked"), "stderr leaked into: {text}");
            assert_eq!(text, FAIL_AUDIO_SOURCE);
        }
    }

    #[test]
    fn our_own_error_inside_a_stream_error_is_still_shown() {
        let err = CrackedError::AudioStream(CrackedError::NoQuery.into());
        assert_eq!(err.to_string(), CrackedError::NoQuery.to_string());
    }

    #[test]
    fn command_failed_display_omits_output() {
        let err =
            CrackedError::CommandFailed("yt-dlp", failed_status(), "DISCORD_TOKEN=leaked".into());
        assert!(!err.to_string().contains("leaked"));
    }

    fn failed_status() -> ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            ExitStatus::from_raw(256)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            ExitStatus::from_raw(1)
        }
    }
}

#[cfg(test)]
mod locked_queue_tests {
    use super::CrackedError;

    #[test]
    fn a_locked_queue_names_its_owner_as_text_or_nobody() {
        let by = |owner: Option<&str>| {
            CrackedError::QueueLocked {
                owner: owner.map(str::to_owned),
            }
            .to_string()
        };
        assert_eq!(
            by(Some("@everyone*")),
            "That's **\\@everyone\\***'s queue, and it's locked here."
        );
        assert_eq!(by(None), "That's someone's queue, and it's locked here.");
    }
}
