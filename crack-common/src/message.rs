use std::{borrow::Cow, fmt::Display};

#[cfg(feature = "crack-osint")]
use crate::messages::SCAN_QUEUED;
use crack_model::{colour, Card, Mention, RoleRef, RoomRef, UserRef};
#[cfg(feature = "crack-osint")]
use crack_osint::virustotal::VirusTotalApiResponse;
use std::time::Duration;

use crate::{
    cards::{EchoLine, NowPlayingCard, QueuedCard},
    errors::CrackedError,
    failure,
    format::{duration_to_string, TrackLabel, INLINE_TITLE_MAX},
    messages::{
        queues_saved, ADDED_QUEUE, ALREADY_HERE, AUTOPAUSE_OFF, AUTOPAUSE_ON, AUTOPLAY_OFF,
        AUTOPLAY_ON, AUTO_ROLE, BANNED, BUG, BUG_END, CATEGORY_CREATED, CHANNEL_DELETED,
        CHANNEL_SIZE_SET, CLEANED, CLEARED, COINFLIP, DEAFENED, DEAFENED_FAIL, ERROR,
        FAIL_INVALID_IP, GP_CLOSED_BY_HOST, GP_ENDED_BY, GP_ROUND_SKIPPED, GP_SUBMITTED,
        GP_SUBMITTED_IN_VC, GP_SUBMITTED_OF, GP_SUBMITTED_REPLACED, GP_VOTEFULL_ALREADY,
        GP_VOTEFULL_CARRIED, GP_VOTEFULL_COUNTED, GP_VOTEFULL_NEEDED, GP_VOTEFULL_PASSED,
        GP_VOTEFULL_ROOM, GP_VOTEFULL_ROOM_NEEDED, GP_VOTESKIP_CARRIED, GP_VOTESKIP_COUNTED,
        GP_VOTESKIP_NEEDED, GP_VOTESKIP_OWN, GP_VOTESKIP_PASSED, GP_VOTESKIP_PULLED,
        GP_VOTESKIP_ROOM, GP_VOTESKIP_ROOM_NEEDED, GP_VOTESKIP_SO_FAR, GP_WINDOW_CLOSED_SONGS,
        GRABBED_NOTICE, INVITE_LINK_TEXT, INVITE_TEXT, INVITE_URL, IP_DETAILS, JOINING, KICKED,
        LEAVING, LISTING_CAPPED, LOOP_DISABLED, LOOP_ENABLED, MUTED, NO_AUTO_ROLE, OLD_VOLUME,
        ONETWOFT, OWNERS_ONLY, PAGINATION_COMPLETE, PASSWORD_PWNED, PASSWORD_SAFE, PAUSED,
        PHONE_NUMBER_INFO_ERROR, PLAY_FAILED_BLOCKED_DOMAIN, PLAY_LOG, PLAY_PLAYLIST,
        PLAY_QUEUED_PENDING, PREFIXES, PREMIUM, PREMIUM_PLUG, PREMIUM_THANKS, PROGRESS_LOADING,
        QUEUE_NOW_PLAYING, REMOVED_QUEUE_MULTIPLE, RESUMED, ROLE_CREATED, ROLE_DELETED,
        ROLE_NOT_FOUND, SEARCHING, SEEKED, SEEK_FAIL, SHUFFLED_SUCCESS, SKIPPED, SKIPPED_ALL,
        SKIPPED_TO, SKIP_VOTE_EMOJI, SKIP_VOTE_MISSING, SKIP_VOTE_USER, SONG_MOVED,
        SONG_MOVED_FROM, SONG_MOVED_TO, SPOTIFY_LISTING_SHORT, STATUS_FINISHED_TITLE, STOPPED,
        SUBCOMMAND_NOT_FOUND, TEXT_CHANNEL_CREATED, TIMEOUT, UNBANNED, UNDEAFENED, UNDEAFENED_FAIL,
        UNMUTED, UNTIL, VERSION, VERSION_LATEST, VERSION_LATEST_HASH, VOICE_CHANNEL_CREATED,
        VOLUME, VOTE_TOPGG_NOT_VOTED, VOTE_TOPGG_VOTED, WAYBACK_SNAPSHOT,
    },
};

pub const RELEASES_LINK: &str = "https://github.com/cycle-five/cracktunes/releases";
pub const REPO_LINK: &str = "https://github.com/cycle-five/cracktunes/";

#[repr(u8)]
#[derive(Debug)]
pub enum CrackedMessage {
    AutopauseOff,
    AutopauseOn,
    AutoplayOff,
    AutoplayOn,
    AutoRole(RoleRef),
    BugNone(String),
    CategoryCreated {
        channel_id: RoomRef,
        channel_name: String,
    },
    CountryName(String),
    Coinflip(bool),
    ChannelSizeSet {
        id: RoomRef,
        name: String,
        size: u32,
    },
    ChannelDeleted {
        channel_id: RoomRef,
        channel_name: String,
    },
    Clear,
    Clean(i32),
    CrackedError(String),
    CrackedRed(String),
    Card(Box<Card>),
    CommandFound(String),
    DiceRoll {
        dice: u32,
        sides: u32,
        results: Vec<u32>,
    },
    DomainInfo(String),
    Error,
    GrabbedNotice,
    InvalidIP(String),
    InviteLink,
    IPDetails(String),
    IPVersion(String),
    Leaving,
    LoopDisable,
    LoopEnable,
    NoAutoRole,
    NowPlaying,
    Other(String),
    OwnersOnly,
    PaginationComplete,
    Pause,
    PasswordPwned,
    PasswordSafe,
    Paywall(String),
    PhoneNumberInfo(String),
    PhoneNumberInfoError,
    PlayDomainBanned {
        domain: String,
    },
    PlaylistQueued,
    PlaylistQueuing(String),
    PlayLog(Vec<String>),
    Pong,
    Prefixes(Vec<String>),
    Premium(bool),
    PremiumPlug,
    PremiumThanks,
    RemoveMultiple,
    Resume,
    RoleCreated {
        role_id: RoleRef,
        role_name: String,
    },
    RoleDeleted {
        role_id: RoleRef,
        role_name: String,
    },
    RoleNotFound,
    #[cfg(feature = "crack-osint")]
    ScanResult {
        result: VirusTotalApiResponse,
    },
    #[cfg(feature = "crack-osint")]
    ScanResultQueued {
        id: String,
    },
    Search,
    Seek {
        timestamp: String,
    },
    SeekFail {
        timestamp: Cow<'static, String>,
        error: String,
    },
    Shuffle,
    Skip,
    SkipAll,
    SkipTo(TrackLabel),
    Stop,
    /// A reply to an emptied room, with the people whose queues were saved.
    SavedQueues {
        said: Box<CrackedMessage>,
        people: usize,
    },
    SubcommandNotFound {
        group: Cow<'static, String>,
        subcommand: Cow<'static, String>,
    },
    SocialMediaResponse {
        response: String,
    },
    SongMoved {
        at: usize,
        to: usize,
    },
    SongQueued(TrackLabel),
    /// A Spotify listing that sleevenote could only partly read.
    ///
    /// Only built when `missing > 0`: a whole listing says nothing, and a page
    /// that declared no total cannot claim a shortfall either way.
    SpotifyListingShort {
        /// Items sleevenote saw, playable or not.
        seen: u64,
        /// Items Spotify declared the listing held.
        declared: u32,
        /// Declared items never seen. Always non-zero.
        missing: u64,
    },
    /// A listing cut to the bot's `playlist_limit`: the first `kept` of
    /// `total` songs were queued.
    ListingCapped {
        kept: usize,
        total: usize,
    },
    Summon {
        room: RoomRef,
    },
    /// `/summon` into the channel the bot is already in. Deliberately not
    /// [`Self::Summon`]: that one says "Joining", which would be a claim about
    /// something that did not happen.
    AlreadyHere {
        room: RoomRef,
    },
    TextChannelCreated {
        channel_id: RoomRef,
        channel_name: String,
    },
    Uptime {
        mention: String,
        seconds: u64,
    },
    UserTimeout {
        id: UserRef,
        timeout_until: String,
    },
    UserKicked {
        id: UserRef,
    },
    UserBanned {
        id: UserRef,
    },
    UserUnbanned {
        id: UserRef,
    },
    UserMuted {
        id: UserRef,
    },
    UserUnmuted {
        id: UserRef,
    },
    UserDeafened {
        id: UserRef,
    },
    UserDeafenedFail {
        id: UserRef,
    },
    UserUndeafened {
        id: UserRef,
    },
    UserUndeafenedFail {
        id: UserRef,
    },
    Version {
        current: String,
        hash: String,
    },
    VoteTopggVoted,
    VoteTopggNotVoted,
    VoteSkip {
        id: UserRef,
        missing: usize,
    },
    VoiceChannelCreated {
        channel_name: String,
    },
    Volume {
        vol: f32,
        old_vol: f32,
    },
    WaybackSnapshot {
        url: String,
    },
    WelcomeSettings(String),
    // Guilty pleasure game (`commands::music::gp`). Appended last so the
    // discriminants of the variants above are unchanged.
    GpSubmitted {
        title: String,
        replaced: bool,
        submitted: usize,
        of: usize,
    },
    GpRoundSkipped,
    GpEnded {
        by: String,
    },
    GpWindowClosed {
        count: usize,
    },
    /// To the voter alone: their vote is in.
    GpVoteSkipCounted {
        votes: usize,
        needed: usize,
    },
    /// To the room: a vote is in, from nobody in particular.
    GpVoteSkipRoom {
        needed: usize,
    },
    /// To the voter alone: theirs was the vote that carried it.
    GpVoteSkipCarried,
    GpVoteSkipPassed,
    GpVoteSkipOwnSong,
    /// To the room: the submitter pulled their own song.
    GpVoteSkipPulled,
    GpVoteFullCounted {
        votes: usize,
        needed: usize,
    },
    GpVoteFullRoom {
        needed: usize,
    },
    GpVoteFullCarried,
    GpVoteFullPassed,
    GpVoteFullAlready,
    EphemeralRepliesOn,
    EphemeralRepliesOff,
    // Appended at the end: `PartialEq` compares discriminants.
    NowPlayingCard(Box<NowPlayingCard>),
    Finished,
    TrackFailed {
        listed: Vec<failure::Failure>,
        more: usize,
    },
    Echo(Box<EchoLine>),
    Queued(Box<QueuedCard>),
    /// A `/play` that holds its place in the queue while the track resolves.
    QueuedPending {
        label: String,
    },
    ControlEchoesOn,
    ControlEchoesOff,
    ButtonOutOfDate,
    /// Every `/gp` message, rendered by `gp::render_card`.
    Gp(Box<dyn crate::render::Payload>),
    NowPlayingButtonsDisabled,
    NowPlayingButtonsOn,
    NowPlayingButtonsOff,
    QueueResumed,
    /// Every voice-room message, rendered by `rooms::card::render_card`.
    Room(Box<dyn crate::render::Payload>),
    /// A mod log entry, rendered by `modlog::event::render`.
    ModLog(Box<dyn crate::render::Payload>),
    /// What `/playmode` reports: the mode in force, and whether it is the
    /// bot's default rather than the server's own choice.
    PlayModeIs {
        mode: String,
        is_default: bool,
    },
    /// `/playmode` changed it. `is_default`: the server now follows the bot's
    /// default.
    PlayModeSet {
        mode: String,
        is_default: bool,
    },
    /// What `/queueview` reports: the form in force, and whether it is the
    /// bot's default rather than the server's own choice.
    QueueViewIs {
        form: String,
        is_default: bool,
    },
    /// `/queueview` changed it. `is_default`: the server now follows the bot's
    /// default.
    QueueViewSet {
        form: String,
        is_default: bool,
    },
}

impl CrackedMessage {
    /// Embed or plain text. Decided per variant, once. Every message is an
    /// embed today: `Pong`, `Version` and `Prefixes` are all sent as embeds
    /// at their call sites. `Text` is for Task 9's text replies.
    #[must_use]
    pub fn style(&self) -> crate::render::Style {
        crate::render::Style::Embed
    }

    /// The embed colour, 0xRRGGBB.
    #[must_use]
    pub fn colour(&self) -> u32 {
        match self {
            Self::Error | Self::CrackedError(_) | Self::CrackedRed(_) => colour::RED,
            Self::Other(_) => colour::GOLD,
            _ => colour::BLUE,
        }
    }

    fn discriminant(&self) -> u8 {
        unsafe { *(self as *const Self as *const u8) }
    }
}

impl PartialEq for CrackedMessage {
    fn eq(&self, other: &Self) -> bool {
        self.discriminant() == other.discriminant()
    }
}

impl CrackedMessage {
    /// This reply, saying too that `people`'s queues were saved; as it is when
    /// nobody's was.
    #[must_use]
    pub fn saving(self, people: usize) -> Self {
        if people == 0 {
            return self;
        }
        Self::SavedQueues {
            said: Box::new(self),
            people,
        }
    }
}

/// A user's mention and raw id, the two ways the moderation lines name them.
fn user_parts(id: &UserRef) -> (Mention, &str) {
    (Mention::User(id.clone()), id.raw().as_str())
}

impl Display for CrackedMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AutoplayOff => f.write_str(AUTOPLAY_OFF),
            Self::AutoplayOn => f.write_str(AUTOPLAY_ON),
            Self::AutoRole(role_id) => {
                f.write_str(&format!("{} {}", AUTO_ROLE, Mention::Role(role_id.clone())))
            },
            Self::BugNone(variable) => f.write_str(&format!("{} {} {}", BUG, variable, BUG_END)),
            Self::InvalidIP(ip) => f.write_str(&format!("{} {}", ip, FAIL_INVALID_IP)),
            Self::InviteLink => f.write_str(&format!(
                "{} [{}]({})",
                INVITE_TEXT, INVITE_LINK_TEXT, INVITE_URL
            )),
            Self::IPDetails(ip) => f.write_str(&format!("{} **{}**", IP_DETAILS, ip)),
            Self::IPVersion(ipv) => f.write_str(&format!("**{}**", ipv)),
            Self::AutopauseOff => f.write_str(AUTOPAUSE_OFF),
            Self::AutopauseOn => f.write_str(AUTOPAUSE_ON),
            Self::CountryName(name) => f.write_str(name),
            Self::Coinflip(heads) => f.write_str(&format!("{} {}", COINFLIP, heads)),
            Self::Clear => f.write_str(CLEARED),
            Self::Clean(n) => f.write_str(&format!("{} {}!", CLEANED, n)),
            Self::ChannelSizeSet { id, name, size } => f.write_str(&format!(
                "{} {} {} {}",
                CHANNEL_SIZE_SET,
                name,
                id.raw().as_str(),
                size
            )),
            Self::ChannelDeleted {
                channel_id,
                channel_name,
            } => f.write_str(&format!(
                "{} {} {}",
                CHANNEL_DELETED,
                channel_id.raw().as_str(),
                channel_name
            )),
            Self::CrackedError(err) => f.write_str(err),
            Self::CrackedRed(s) => f.write_str(s),
            Self::Card(card) => f.write_str(&format!("{:#?}", card)),
            Self::CommandFound(s) => f.write_str(s),
            Self::DomainInfo(info) => f.write_str(info),
            Self::DiceRoll {
                dice,
                sides,
                results,
            } => f.write_str(crate::DICE_ROLL!(dice, sides, results)),
            Self::Error => f.write_str(ERROR),
            Self::GrabbedNotice => f.write_str(GRABBED_NOTICE),
            Self::Leaving => f.write_str(LEAVING),
            Self::LoopDisable => f.write_str(LOOP_DISABLED),
            Self::LoopEnable => f.write_str(LOOP_ENABLED),
            Self::NoAutoRole => f.write_str(NO_AUTO_ROLE),
            Self::NowPlaying => f.write_str(QUEUE_NOW_PLAYING),
            Self::Other(message) => f.write_str(message),
            Self::OwnersOnly => f.write_str(OWNERS_ONLY),
            Self::PaginationComplete => f.write_str(PAGINATION_COMPLETE),
            Self::PasswordPwned => f.write_str(PASSWORD_PWNED),
            Self::PasswordSafe => f.write_str(PASSWORD_SAFE),
            Self::Pause => f.write_str(PAUSED),
            Self::Paywall(url) => f.write_str(&format!("{}{}", ONETWOFT, url)),
            Self::PhoneNumberInfo(info) => f.write_str(info),
            Self::PhoneNumberInfoError => f.write_str(PHONE_NUMBER_INFO_ERROR),
            Self::PlaylistQueuing(name) => f.write_str(&format!("Queuing **{}**", name)),
            Self::PlaylistQueued => f.write_str(PLAY_PLAYLIST),
            Self::SpotifyListingShort {
                seen,
                declared,
                missing,
            } => f.write_str(&format!(
                "⚠️ **{seen} of {declared}** — {missing} {SPOTIFY_LISTING_SHORT}"
            )),
            Self::ListingCapped { kept, total } => {
                f.write_str(&format!("⚠️ **{kept} of {total}** {LISTING_CAPPED}"))
            },
            Self::PlayDomainBanned { domain } => {
                f.write_str(&format!("⚠️ **{}** {}", domain, PLAY_FAILED_BLOCKED_DOMAIN))
            },
            Self::PlayLog(log) => f.write_str(&format!("{}\n{}", PLAY_LOG, log.join("\n"))),
            Self::Pong => f.write_str("Pong"),
            Self::Prefixes(prefixes) => {
                f.write_str(&format!("{} {}", PREFIXES, prefixes.join(", ")))
            },
            Self::Premium(premium) => f.write_str(&format!("{} {}", PREMIUM, premium)),
            Self::PremiumPlug => f.write_str(PREMIUM_PLUG),
            Self::PremiumThanks => f.write_str(PREMIUM_THANKS),
            #[cfg(feature = "crack-osint")]
            Self::ScanResult { result } => {
                f.write_str(&format!("{}", result.data.attributes.stats))
            },
            #[cfg(feature = "crack-osint")]
            Self::ScanResultQueued { id } => f.write_str(&format!("{} {}", SCAN_QUEUED, id)),
            Self::Search => f.write_str(SEARCHING),

            Self::RemoveMultiple => f.write_str(REMOVED_QUEUE_MULTIPLE),
            Self::Resume => f.write_str(RESUMED),
            Self::RoleCreated { role_id, role_name } => f.write_str(&format!(
                "{} {} {}",
                ROLE_CREATED,
                role_id.raw().as_str(),
                role_name
            )),
            Self::RoleDeleted { role_id, role_name } => f.write_str(&format!(
                "{} {} {}",
                ROLE_DELETED,
                role_id.raw().as_str(),
                role_name
            )),
            Self::RoleNotFound => f.write_str(ROLE_NOT_FOUND),
            Self::Shuffle => f.write_str(SHUFFLED_SUCCESS),
            Self::Stop => f.write_str(STOPPED),
            Self::SavedQueues { said, people } => {
                write!(f, "{said} {}", queues_saved(*people))
            },
            Self::SubcommandNotFound { group, subcommand } => f.write_str(
                &SUBCOMMAND_NOT_FOUND
                    .replace("{group}", group)
                    .replace("{subcommand}", subcommand),
            ),
            Self::VoteSkip { id, missing } => f.write_str(&format!(
                "{}{} {} {} {}",
                SKIP_VOTE_EMOJI,
                Mention::User(id.clone()),
                SKIP_VOTE_USER,
                missing,
                SKIP_VOTE_MISSING
            )),
            Self::SocialMediaResponse { response } => f.write_str(response),
            Self::SongMoved { at, to } => f.write_str(&format!(
                "{} {} {} {} {}.",
                SONG_MOVED, SONG_MOVED_FROM, SONG_MOVED_TO, at, to
            )),
            Self::SongQueued(label) => f.write_str(&format!(
                "{} {}",
                ADDED_QUEUE,
                label.linked(INLINE_TITLE_MAX)
            )),
            Self::Seek { timestamp } => f.write_str(&format!("{} **{}**!", SEEKED, timestamp)),
            Self::SeekFail { timestamp, error } => {
                f.write_str(&format!("{} **{}**!\n{}", SEEK_FAIL, timestamp, error))
            },
            Self::Skip => f.write_str(SKIPPED),
            Self::SkipAll => f.write_str(SKIPPED_ALL),
            Self::SkipTo(label) => f.write_str(&format!(
                "{} {}!",
                SKIPPED_TO,
                label.linked(INLINE_TITLE_MAX)
            )),
            Self::NowPlayingCard(_) => f.write_str(QUEUE_NOW_PLAYING),
            Self::Finished => f.write_str(STATUS_FINISHED_TITLE),
            Self::TrackFailed { listed, more } => f.write_str(&failure::render_text(listed, *more)),
            Self::Echo(line) => f.write_str(&line.line()),
            Self::Queued(card) => f.write_str(card.author),
            Self::QueuedPending { label } => f.write_str(&format!(
                "{} **{}** • {}",
                PLAY_QUEUED_PENDING,
                crate::format::escape(label),
                PROGRESS_LOADING
            )),
            Self::Summon { room } => {
                f.write_str(&format!("{} **{}**!", JOINING, Mention::Room(room.clone())))
            },
            Self::AlreadyHere { room } => f.write_str(&format!(
                "{} **{}**!",
                ALREADY_HERE,
                Mention::Room(room.clone())
            )),
            Self::TextChannelCreated {
                channel_id,
                channel_name,
            } => f.write_str(&format!(
                "{} {} {}",
                TEXT_CHANNEL_CREATED,
                channel_id.raw().as_str(),
                channel_name
            )),
            Self::CategoryCreated {
                channel_id,
                channel_name,
            } => f.write_str(&format!(
                "{} {} {}",
                CATEGORY_CREATED,
                channel_id.raw().as_str(),
                channel_name
            )),
            Self::Uptime { mention, seconds } => f.write_str(&format!(
                "**{}**\n {}",
                mention,
                duration_to_string(Duration::from_secs(*seconds)),
            )),
            Self::UserTimeout { id, timeout_until } => {
                let mention = Mention::User(id.clone());
                let id = id.raw().as_str();
                f.write_str(&format!(
                    "{TIMEOUT}\n{mention} ({id})\n{UNTIL}: {timeout_until}"
                ))
            },
            Self::UserKicked { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{KICKED}\n{mention} ({id})"))
            },
            Self::UserBanned { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{BANNED}\n{mention} ({id})"))
            },
            Self::UserUnbanned { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{UNBANNED}\n{mention} ({id})"))
            },
            Self::UserUndeafened { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{} {} {}", UNDEAFENED, mention, id))
            },
            Self::UserDeafened { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{DEAFENED}\n{mention}({id})"))
            },
            Self::UserDeafenedFail { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{DEAFENED_FAIL}\n{mention} ({id})"))
            },
            Self::UserUndeafenedFail { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{UNDEAFENED_FAIL}\n{mention} ({id})"))
            },
            Self::UserMuted { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{MUTED}\n{mention} {id}"))
            },
            Self::UserUnmuted { id } => {
                let (mention, id) = user_parts(id);
                f.write_str(&format!("{UNMUTED}\n{mention} {id}"))
            },
            Self::Version { current, hash } => f.write_str(&format!(
                "{} [{}]({}/tag/v{})\n{}({}/latest)\n{}({}tree/{})",
                VERSION,
                current,
                RELEASES_LINK,
                current,
                VERSION_LATEST,
                RELEASES_LINK,
                VERSION_LATEST_HASH,
                REPO_LINK,
                hash,
            )),
            Self::VoiceChannelCreated { channel_name } => {
                f.write_str(&format!("{} {}", VOICE_CHANNEL_CREATED, channel_name))
            },
            Self::VoteTopggVoted => f.write_str(VOTE_TOPGG_VOTED),
            Self::VoteTopggNotVoted => f.write_str(VOTE_TOPGG_NOT_VOTED),
            Self::Volume { vol, old_vol } => {
                f.write_str(&format!("{}: {}\n{}: {}", VOLUME, vol, OLD_VOLUME, old_vol))
            },
            Self::WaybackSnapshot { url } => f.write_str(&format!("{} {}", WAYBACK_SNAPSHOT, url)),
            Self::WelcomeSettings(settings) => f.write_str(settings),
            Self::GpSubmitted {
                title,
                replaced,
                submitted,
                of,
            } => {
                let lead = if *replaced {
                    GP_SUBMITTED_REPLACED
                } else {
                    GP_SUBMITTED
                };
                if *of > 0 {
                    f.write_str(&format!(
                        "{} **{}** ({} {} {} {})",
                        lead, title, submitted, GP_SUBMITTED_OF, of, GP_SUBMITTED_IN_VC
                    ))
                } else {
                    f.write_str(&format!(
                        "{} **{}** ({} {})",
                        lead, title, submitted, GP_SUBMITTED_OF
                    ))
                }
            },
            Self::GpRoundSkipped => f.write_str(GP_ROUND_SKIPPED),
            Self::GpEnded { by } => f.write_str(&format!("{} {}", GP_ENDED_BY, by)),
            Self::GpWindowClosed { count } => f.write_str(&format!(
                "{} {} {}",
                GP_CLOSED_BY_HOST, count, GP_WINDOW_CLOSED_SONGS
            )),
            Self::GpVoteSkipCounted { votes, needed } => f.write_str(&format!(
                "{} {} {} {} {}",
                GP_VOTESKIP_COUNTED, votes, GP_VOTESKIP_SO_FAR, needed, GP_VOTESKIP_NEEDED
            )),
            Self::GpVoteSkipRoom { needed } => f.write_str(&format!(
                "{} {} {}",
                GP_VOTESKIP_ROOM, needed, GP_VOTESKIP_ROOM_NEEDED
            )),
            Self::GpVoteSkipCarried => f.write_str(GP_VOTESKIP_CARRIED),
            Self::GpVoteSkipPassed => f.write_str(GP_VOTESKIP_PASSED),
            Self::GpVoteSkipOwnSong => f.write_str(GP_VOTESKIP_OWN),
            Self::GpVoteSkipPulled => f.write_str(GP_VOTESKIP_PULLED),
            Self::GpVoteFullCounted { votes, needed } => f.write_str(&format!(
                "{} {} {} {} {}",
                GP_VOTEFULL_COUNTED, votes, GP_VOTESKIP_SO_FAR, needed, GP_VOTEFULL_NEEDED
            )),
            Self::GpVoteFullRoom { needed } => f.write_str(&format!(
                "{} {} {}",
                GP_VOTEFULL_ROOM, needed, GP_VOTEFULL_ROOM_NEEDED
            )),
            Self::GpVoteFullCarried => f.write_str(GP_VOTEFULL_CARRIED),
            Self::GpVoteFullPassed => f.write_str(GP_VOTEFULL_PASSED),
            Self::GpVoteFullAlready => f.write_str(GP_VOTEFULL_ALREADY),
            Self::EphemeralRepliesOn => f.write_str(crate::messages::EPHEMERAL_REPLIES_ON),
            Self::EphemeralRepliesOff => f.write_str(crate::messages::EPHEMERAL_REPLIES_OFF),
            Self::PlayModeIs { mode, is_default } => {
                f.write_str(&crate::messages::play_mode_is(mode, *is_default))
            },
            Self::PlayModeSet { mode, is_default } => {
                f.write_str(&crate::messages::play_mode_set(mode, *is_default))
            },
            Self::QueueViewIs { form, is_default } => {
                f.write_str(&crate::messages::queue_view_is(form, *is_default))
            },
            Self::QueueViewSet { form, is_default } => {
                f.write_str(&crate::messages::queue_view_set(form, *is_default))
            },
            Self::ControlEchoesOn => f.write_str(crate::messages::CONTROL_ECHOES_ON),
            Self::ControlEchoesOff => f.write_str(crate::messages::CONTROL_ECHOES_OFF),
            Self::ButtonOutOfDate => f.write_str(crate::messages::BUTTON_OUT_OF_DATE),
            Self::Gp(card) => write!(f, "{card}"),
            Self::NowPlayingButtonsDisabled => f.write_str(crate::messages::NP_BUTTONS_DISABLED),
            Self::NowPlayingButtonsOn => f.write_str(crate::messages::NP_BUTTONS_ON),
            Self::NowPlayingButtonsOff => f.write_str(crate::messages::NP_BUTTONS_OFF),
            Self::QueueResumed => f.write_str(crate::messages::QUEUE_RESUMED),
            Self::Room(card) => write!(f, "{card}"),
            Self::ModLog(event) => write!(f, "{event}"),
        }
    }
}

impl From<CrackedMessage> for Cow<'_, str> {
    fn from(message: CrackedMessage) -> Self {
        message.to_string().into()
    }
}

impl From<CrackedMessage> for String {
    fn from(message: CrackedMessage) -> Self {
        message.to_string()
    }
}

impl From<CrackedError> for CrackedMessage {
    fn from(error: CrackedError) -> Self {
        Self::CrackedError(error.to_string())
    }
}

impl Default for CrackedMessage {
    fn default() -> Self {
        Self::Other("(default)".to_string())
    }
}

impl From<CrackedMessage> for crate::CrackedHowResult<CrackedMessage> {
    fn from(msg: CrackedMessage) -> crate::CrackedHowResult<CrackedMessage> {
        crate::CrackedHowResult::Ok(msg)
    }
}

#[cfg(test)]
mod test {
    use super::CrackedMessage;
    use crack_types::discord::ToRef;
    use serenity::all as serenity;

    #[test]
    fn a_capped_listing_says_how_many_of_how_many_were_queued() {
        let line = CrackedMessage::ListingCapped {
            kept: 300,
            total: 1042,
        }
        .to_string();
        assert!(line.contains("**300 of 1042**"), "{line}");
        assert!(line.ends_with(crate::messages::LISTING_CAPPED), "{line}");
    }

    #[test]
    fn premium_thanks_displays_the_thanks() {
        use crate::messages::PREMIUM_THANKS;

        assert_eq!(CrackedMessage::PremiumThanks.to_string(), PREMIUM_THANKS);
    }

    #[test]
    fn ephemeral_replies_messages_say_what_changed() {
        use crate::messages::{EPHEMERAL_REPLIES_OFF, EPHEMERAL_REPLIES_ON};

        assert_eq!(
            CrackedMessage::EphemeralRepliesOn.to_string(),
            EPHEMERAL_REPLIES_ON
        );
        assert_eq!(
            CrackedMessage::EphemeralRepliesOff.to_string(),
            EPHEMERAL_REPLIES_OFF
        );
    }

    #[test]
    fn play_mode_messages_name_the_mode_and_who_chose_it() {
        let own = CrackedMessage::PlayModeIs {
            mode: "round_robin".into(),
            is_default: false,
        }
        .to_string();
        assert!(own.contains("round_robin"), "{own}");
        assert!(own.contains("this server's choice"), "{own}");

        let default = CrackedMessage::PlayModeIs {
            mode: "linear".into(),
            is_default: true,
        }
        .to_string();
        assert!(default.contains("linear"), "{default}");
        assert!(default.contains("the bot's default"), "{default}");

        let set = CrackedMessage::PlayModeSet {
            mode: "round_robin".into(),
            is_default: false,
        }
        .to_string();
        assert!(set.contains("round_robin"), "{set}");
        let reset = CrackedMessage::PlayModeSet {
            mode: "linear".into(),
            is_default: true,
        }
        .to_string();
        assert!(reset.contains("the bot's default"), "{reset}");
    }

    #[test]
    fn queue_view_messages_name_the_form_and_who_chose_it() {
        let own = CrackedMessage::QueueViewIs {
            form: "collapsed".into(),
            is_default: false,
        }
        .to_string();
        assert!(own.contains("collapsed"), "{own}");
        assert!(own.contains("queue view"), "{own}");
        assert!(own.contains("this server's choice"), "{own}");

        let default = CrackedMessage::QueueViewIs {
            form: "full".into(),
            is_default: true,
        }
        .to_string();
        assert!(default.contains("full"), "{default}");
        assert!(default.contains("the bot's default"), "{default}");

        let set = CrackedMessage::QueueViewSet {
            form: "collapsed".into(),
            is_default: false,
        }
        .to_string();
        assert!(set.contains("collapsed"), "{set}");
        assert!(set.contains("queue view"), "{set}");
        let reset = CrackedMessage::QueueViewSet {
            form: "full".into(),
            is_default: true,
        }
        .to_string();
        assert!(reset.contains("the bot's default"), "{reset}");
    }

    #[test]
    fn control_echoes_messages_say_what_changed() {
        assert_eq!(
            CrackedMessage::ControlEchoesOn.to_string(),
            "📣 Button and dashboard controls now post a line in the channel."
        );
        assert_eq!(
            CrackedMessage::ControlEchoesOff.to_string(),
            "🔇 Button and dashboard controls no longer post a line in the channel."
        );
    }

    #[test]
    fn now_playing_buttons_messages_say_what_changed() {
        assert_eq!(
            CrackedMessage::NowPlayingButtonsOn.to_string(),
            "🎛️ The now-playing message now has buttons."
        );
        assert_eq!(
            CrackedMessage::NowPlayingButtonsOff.to_string(),
            "🚫 The now-playing message no longer has buttons. The commands still work."
        );
    }

    #[test]
    fn test_discriminant() {
        let message = CrackedMessage::AutopauseOff;
        assert_eq!(message.discriminant(), 0);

        let message = CrackedMessage::AutopauseOn;
        assert_eq!(message.discriminant(), 1);

        let message = CrackedMessage::AutoplayOff;
        assert_eq!(message.discriminant(), 2);

        let message = CrackedMessage::AutoplayOn;
        assert_eq!(message.discriminant(), 3);

        let message = CrackedMessage::Clear;
        assert_eq!(message.discriminant(), 11);
    }

    #[test]
    fn test_gp_messages_display() {
        use crate::messages::{
            GP_CLOSED_BY_HOST, GP_ENDED_BY, GP_ROUND_SKIPPED, GP_SUBMITTED, GP_SUBMITTED_REPLACED,
            GP_VOTEFULL_CARRIED, GP_VOTEFULL_ROOM, GP_VOTEFULL_ROOM_NEEDED, GP_VOTESKIP_CARRIED,
            GP_VOTESKIP_PULLED, GP_VOTESKIP_ROOM, GP_VOTESKIP_ROOM_NEEDED, GP_WINDOW_CLOSED_SONGS,
        };

        let msg = CrackedMessage::GpSubmitted {
            title: "Never Gonna Give You Up".to_string(),
            replaced: false,
            submitted: 2,
            of: 4,
        };
        let s = msg.to_string();
        assert!(s.starts_with(GP_SUBMITTED), "{s}");
        assert!(s.contains("**Never Gonna Give You Up**"), "{s}");
        assert!(s.contains("2 in 4"), "{s}");
        let msg = CrackedMessage::GpSubmitted {
            title: "x".to_string(),
            replaced: true,
            submitted: 1,
            of: 0,
        };
        let s = msg.to_string();
        assert!(s.starts_with(GP_SUBMITTED_REPLACED), "{s}");
        assert!(s.ends_with("(1 in)"), "{s}");

        // A vote answers the voter and the room separately; only the voter's
        // line carries the count so far, and the room's names nobody.
        assert_eq!(
            CrackedMessage::GpVoteSkipRoom { needed: 2 }.to_string(),
            format!("{} 2 {}", GP_VOTESKIP_ROOM, GP_VOTESKIP_ROOM_NEEDED)
        );
        assert_eq!(
            CrackedMessage::GpVoteFullRoom { needed: 1 }.to_string(),
            format!("{} 1 {}", GP_VOTEFULL_ROOM, GP_VOTEFULL_ROOM_NEEDED)
        );
        assert_eq!(
            CrackedMessage::GpVoteSkipCarried.to_string(),
            GP_VOTESKIP_CARRIED
        );
        assert_eq!(
            CrackedMessage::GpVoteSkipPulled.to_string(),
            GP_VOTESKIP_PULLED
        );
        assert_eq!(
            CrackedMessage::GpVoteFullCarried.to_string(),
            GP_VOTEFULL_CARRIED
        );
        for room in [
            CrackedMessage::GpVoteSkipRoom { needed: 1 },
            CrackedMessage::GpVoteSkipPassed,
            CrackedMessage::GpVoteSkipPulled,
            CrackedMessage::GpVoteFullRoom { needed: 1 },
            CrackedMessage::GpVoteFullPassed,
        ] {
            let s = room.to_string();
            assert!(!s.contains("<@"), "a room message must mention nobody: {s}");
        }

        assert_eq!(
            CrackedMessage::GpWindowClosed { count: 3 }.to_string(),
            format!("{} 3 {}", GP_CLOSED_BY_HOST, GP_WINDOW_CLOSED_SONGS)
        );

        assert_eq!(CrackedMessage::GpRoundSkipped.to_string(), GP_ROUND_SKIPPED);
        assert_eq!(
            CrackedMessage::GpEnded {
                by: "alice".to_string()
            }
            .to_string(),
            format!("{} alice", GP_ENDED_BY)
        );

        // Appended after every existing variant, so the discriminants the
        // `test_discriminant` test pins are untouched.
        assert!(
            CrackedMessage::GpRoundSkipped.discriminant()
                > CrackedMessage::WelcomeSettings(String::new()).discriminant()
        );
    }

    #[test]
    fn test_eq() {
        let message = CrackedMessage::AutopauseOff;
        assert_eq!(message, CrackedMessage::AutopauseOff);

        let message = CrackedMessage::AutopauseOn;
        assert_eq!(message, CrackedMessage::AutopauseOn);

        let message = CrackedMessage::BugNone("test".to_string());
        assert_eq!(message, CrackedMessage::BugNone("test".to_string()));

        let message = CrackedMessage::InvalidIP("test".to_string());
        assert_eq!(message, CrackedMessage::InvalidIP("test".to_string()));

        let message = CrackedMessage::IPDetails("test".to_string());
        assert_eq!(message, CrackedMessage::IPDetails("test".to_string()));

        let message = CrackedMessage::IPVersion("test".to_string());
        assert_eq!(message, CrackedMessage::IPVersion("test".to_string()));

        let message = CrackedMessage::AutopauseOff;
        assert_eq!(message, CrackedMessage::AutopauseOff);

        let message = CrackedMessage::AutopauseOn;
        assert_eq!(message, CrackedMessage::AutopauseOn);

        let message = CrackedMessage::CountryName("test".to_string());
        assert_eq!(message, CrackedMessage::CountryName("test".to_string()));

        let message = CrackedMessage::Clear;
        assert_eq!(message, CrackedMessage::Clear);

        let message = CrackedMessage::Clean(1);
        assert_eq!(message, CrackedMessage::Clean(1));

        let message = CrackedMessage::ChannelSizeSet {
            id: serenity::GenericChannelId::default().to_ref(),
            name: "test".to_string(),
            size: 1,
        };
        assert_eq!(
            message,
            CrackedMessage::ChannelSizeSet {
                id: serenity::GenericChannelId::default().to_ref(),
                name: "test".to_string(),
                size: 1
            }
        );

        let message = CrackedMessage::ChannelDeleted {
            channel_id: serenity::GenericChannelId::default().to_ref(),
            channel_name: "test".to_string(),
        };
        assert_eq!(
            message,
            CrackedMessage::ChannelDeleted {
                channel_id: serenity::GenericChannelId::default().to_ref(),
                channel_name: "test".to_string()
            }
        );
    }

    #[test]
    fn test_ne() {
        let message = CrackedMessage::AutopauseOff;
        assert_ne!(message, CrackedMessage::AutopauseOn);

        let message = CrackedMessage::AutopauseOn;
        assert_ne!(message, CrackedMessage::AutopauseOff);

        let message = CrackedMessage::BugNone("test".to_string());
        assert_ne!(message, CrackedMessage::InvalidIP("test".to_string()));

        let message = CrackedMessage::InvalidIP("test".to_string());
        assert_ne!(message, CrackedMessage::BugNone("test".to_string()));

        let message = CrackedMessage::IPDetails("test".to_string());
        assert_ne!(message, CrackedMessage::IPVersion("test".to_string()));

        let message = CrackedMessage::IPVersion("test".to_string());
        assert_ne!(message, CrackedMessage::IPDetails("test".to_string()));

        let message = CrackedMessage::AutopauseOff;
        assert_ne!(message, CrackedMessage::AutopauseOn);

        let message = CrackedMessage::AutopauseOn;
        assert_ne!(message, CrackedMessage::AutopauseOff);

        let message = CrackedMessage::CountryName("test".to_string());
        assert_ne!(message, CrackedMessage::Clear);

        let message = CrackedMessage::Clear;
        assert_ne!(message, CrackedMessage::CountryName("test".to_string()));

        let message = CrackedMessage::Clean(1);
        assert_ne!(
            message,
            CrackedMessage::ChannelSizeSet {
                id: serenity::GenericChannelId::default().to_ref(),
                name: "test".to_string(),
                size: 1,
            }
        );

        let message = CrackedMessage::ChannelSizeSet {
            id: serenity::GenericChannelId::default().to_ref(),
            name: "test".to_string(),
            size: 1,
        };
        assert_ne!(message, CrackedMessage::Clean(1));

        let message = CrackedMessage::ChannelDeleted {
            channel_id: serenity::GenericChannelId::default().to_ref(),
            channel_name: "test".to_string(),
        };
        assert_ne!(
            message,
            CrackedMessage::ChannelSizeSet {
                id: serenity::GenericChannelId::default().to_ref(),
                name: "test".to_string(),
                size: 1,
            }
        );
    }

    #[test]
    fn every_changed_variant_displays_as_before() {
        let user = serenity::UserId::new(123).to_ref();
        let role = serenity::RoleId::new(9).to_ref();
        let chan = serenity::GenericChannelId::new(7).to_ref();
        let cases: Vec<(CrackedMessage, &str)> = vec![
            (CrackedMessage::AutoRole(role.clone()), "Auto Role <@&9>"),
            (
                CrackedMessage::CategoryCreated { channel_id: chan.clone(), channel_name: "cat".into() },
                "📝 Created category! 7 cat",
            ),
            (
                CrackedMessage::ChannelSizeSet { id: chan.clone(), name: "vc".into(), size: 4 },
                "🗑\u{fe0f}\u{2002}Channel size set! vc 7 4",
            ),
            (
                CrackedMessage::ChannelDeleted { channel_id: chan.clone(), channel_name: "old".into() },
                "🗑\u{fe0f}\u{2002}Deleted channel! 7 old",
            ),
            (
                CrackedMessage::from(crate::errors::CrackedError::NotConnected),
                "⚠\u{fe0f} I'm not connected to any voice channel!",
            ),
            (
                CrackedMessage::RoleCreated { role_id: role.clone(), role_name: "dj".to_string() },
                "📝 Created role! 9 dj",
            ),
            (
                CrackedMessage::RoleDeleted { role_id: role.clone(), role_name: "dj".to_string() },
                "🗑\u{fe0f} Deleted role! 9 dj",
            ),
            (
                CrackedMessage::SeekFail {
                    timestamp: std::borrow::Cow::Owned("1:30".to_string()),
                    error: "failed to operate on track (handle): track ended".to_string(),
                },
                "❌⏩ Failed to seek to **1:30**!\nfailed to operate on track (handle): track ended",
            ),
            (CrackedMessage::Summon { room: chan.clone() }, "Joining **<#7>**!"),
            (CrackedMessage::AlreadyHere { room: chan.clone() }, "Already in **<#7>**!"),
            (
                CrackedMessage::TextChannelCreated { channel_id: chan.clone(), channel_name: "txt".to_string() },
                "📝 Created text channel! 7 txt",
            ),
            (
                CrackedMessage::UserTimeout { id: user.clone(), timeout_until: "tomorrow".to_string() },
                "⏱\u{fe0f} User Timed Out!\n<@123> (123)\nUntil: tomorrow",
            ),
            (CrackedMessage::UserKicked { id: user.clone() }, "Kicked\n<@123> (123)"),
            (CrackedMessage::UserBanned { id: user.clone() }, "Banned\n<@123> (123)"),
            (CrackedMessage::UserUnbanned { id: user.clone() }, "Unbanned\n<@123> (123)"),
            (CrackedMessage::UserMuted { id: user.clone() }, "Muted\n<@123> 123"),
            (CrackedMessage::UserUnmuted { id: user.clone() }, "Unmuted\n<@123> 123"),
            (CrackedMessage::UserDeafened { id: user.clone() }, "User deafened.\n<@123>(123)"),
            (
                CrackedMessage::UserDeafenedFail { id: user.clone() },
                "User failed to be deafened.\n<@123> (123)",
            ),
            (CrackedMessage::UserUndeafened { id: user.clone() }, "Undeafened <@123> 123"),
            (
                CrackedMessage::UserUndeafenedFail { id: user.clone() },
                "User failed to be undeafened.\n<@123> (123)",
            ),
            (
                CrackedMessage::VoteSkip { id: user.clone(), missing: 2 },
                "🗳<@123> has voted to skip! 2 more vote(s) needed to skip!",
            ),
        ];
        for (msg, expected) in cases {
            assert_eq!(msg.to_string(), expected);
        }
    }

    #[test]
    fn a_cracked_error_becomes_its_text() {
        let msg = CrackedMessage::from(crate::errors::CrackedError::NotConnected);
        assert!(matches!(
            &msg,
            CrackedMessage::CrackedError(text) if text == "⚠\u{fe0f} I'm not connected to any voice channel!"
        ));
    }

    #[test]
    fn colours_are_unchanged() {
        let red = 15_158_332;
        let err = || crate::errors::CrackedError::NotConnected;
        assert_eq!(CrackedMessage::Error.colour(), red);
        assert_eq!(CrackedMessage::from(err()).colour(), red);
        assert_eq!(CrackedMessage::CrackedRed("x".into()).colour(), red);
        assert_eq!(CrackedMessage::Other("x".into()).colour(), 15_844_367);
        assert_eq!(CrackedMessage::Pong.colour(), 3_447_003);
    }

    #[test]
    fn a_pending_play_says_queued_the_label_and_loading() {
        let text = CrackedMessage::QueuedPending {
            label: "a *bold* song".into(),
        }
        .to_string();
        assert!(text.starts_with("📃 Queued"), "{text}");
        assert!(
            text.contains("a \\*bold\\* song"),
            "the label is escaped: {text}"
        );
        assert!(text.ends_with("loading…"), "{text}");
    }

    #[test]
    fn the_queue_resumed_line() {
        assert_eq!(
            CrackedMessage::QueueResumed.to_string(),
            "♻️ Back after a restart — picking up where we left off."
        );
    }
}
