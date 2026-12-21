use crate::errors::CrackedError;
use crate::http_utils::SendMessageParams;
use crate::messaging::cards::NowPlayingCard;
use crate::messaging::discord;
use crate::messaging::format::{
    duration_text, http_url, Progress, TrackLabel, FIELD_MAX, INLINE_TITLE_MAX,
};
use crate::messaging::messages::{PROGRESS_LOADING, UNKNOWN};
use crate::messaging::messages::{
    QUEUE_COLLAPSE, QUEUE_EXPAND, QUEUE_NOTHING_IS_PLAYING, QUEUE_NOW_PLAYING, QUEUE_NO_SONGS,
    QUEUE_PAGE, QUEUE_PAGE_OF, QUEUE_UP_NEXT,
};
use crate::messaging::queue_panel::QueuePress;
use crate::messaging::render::Rendered;
use crate::utils::EMBED_PAGE_SIZE;
use crate::utils::{calculate_num_pages, send_embed_response_poise};
use crate::CrackedResult;
use crate::{
    guild::settings::DEFAULT_LYRICS_PAGE_SIZE,
    utils::{create_paged_embed, PagedStyle},
};
use crate::{messaging::message::CrackedMessage, Context as CrackContext, Error};
use crack_model::{Author, Button, ButtonStyle, Card, Field, Footer, Row};
use crack_music::music::view::{Playback, QueueEntry};
use crack_types::discord::ToRef;
use crack_types::QueueForm;
/// Contains functions for creating embeds and other messages which are used
/// to communicate with the user.
use lyric_finder::LyricResult;
use poise::ReplyHandle;
use serenity::all::GuildId;
use serenity::small_fixed_array::FixedString;
use serenity::{
    all::{CacheHttp, GenericChannelId, Mentionable, UserId},
    all::{CreateMessage, Message},
};
use songbird::input::AuxMetadata;
use std::time::Duration;

//###########################################################################//
// Methods to create embeds for specific messages from services or common
// commands.
//###########################################################################//
//

// ------ Logging output ------ //

/// Create and sends an log message as an embed.
/// FIXME: The avatar_url won't always be available. How do we best handle this?
pub async fn build_log_embed(
    title: &str,
    description: &str,
    avatar_url: &str,
) -> Result<Card, CrackedError> {
    let now_time_str = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    Ok(log_card(title, description, avatar_url, now_time_str))
}

/// [`build_log_embed`] at a given time.
fn log_card(title: &str, description: &str, avatar_url: &str, now_time_str: String) -> Card {
    Card {
        title: Some(title.to_owned()),
        description: Some(description.to_owned()),
        thumbnail: Some(avatar_url.to_owned()),
        footer: Some(Footer {
            text: now_time_str,
            icon_url: None,
        }),
        ..Card::default()
    }
}

/// Build a log embed with(out?) a thumbnail.
pub async fn build_log_embed_thumb(
    guild_name: &str,
    title: &str,
    id: &str,
    description: &str,
    avatar_url: &str,
) -> CrackedResult<Card> {
    let now_time_str = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    Ok(log_thumb_card(
        guild_name,
        title,
        id,
        description,
        avatar_url,
        &now_time_str,
    ))
}

/// [`build_log_embed_thumb`] at a given time.
fn log_thumb_card(
    guild_name: &str,
    title: &str,
    id: &str,
    description: &str,
    avatar_url: &str,
    now_time_str: &str,
) -> Card {
    Card {
        author: Some(Author {
            name: title.to_owned(),
            url: None,
            icon_url: Some(avatar_url.to_owned()),
        }),
        description: Some(description.to_owned()),
        footer: Some(Footer {
            text: format!("{} | {} | {}", guild_name, id, now_time_str),
            icon_url: None,
        }),
        ..Card::default()
    }
}

/// Send a log message as a embed with a thumbnail. An event-log send, not
/// part of the layer: it moves when the event log is migrated.
#[expect(clippy::disallowed_methods, reason = "messaging arc: not migrated yet")]
pub async fn send_log_embed_thumb(
    guild_name: &str,
    channel: &GenericChannelId,
    cache_http: &impl CacheHttp,
    id: &str,
    title: &str,
    description: &str,
    avatar_url: &str,
) -> Result<Message, Error> {
    let card = build_log_embed_thumb(guild_name, title, id, description, avatar_url).await?;

    channel
        .send_message(
            cache_http.http(),
            CreateMessage::new().embed(discord::embed(&card)),
        )
        .await
        .map_err(Into::into)
}

// ------ Queue Display / Interaction ------ //

pub use crate::messaging::cards::requesting_user_to_string;

/// Creates a page of the queue's "Up next": the tracks after the one playing.
async fn create_queue_page(tracks: &[QueueEntry], page: usize) -> String {
    let start_idx = EMBED_PAGE_SIZE * page;
    // `+ 1`: the first track is the one playing, shown above as "Now playing",
    // and `calculate_num_pages` counts only what comes after it. Without it a
    // one-song queue listed that song twice.
    let queue = tracks.iter().skip(start_idx + 1).take(EMBED_PAGE_SIZE);

    let mut entries = Vec::new();
    for (i, t) in queue.enumerate() {
        // A track can have no metadata (a pick nothing resolved a title for).
        // It gets a blank line here, not a panic that kills `/queue`.
        let metadata = t.meta.clone().unwrap_or_default();
        let requester = t.requester_id().unwrap_or(UserId::new(1));
        entries.push(QueueLine {
            number: i + start_idx + 1,
            label: TrackLabel::from_metadata(&metadata),
            pending: t.pending,
            requester,
        });
    }
    let description = fit_page(&entries);

    // An empty embed field is rejected by Discord.
    if description.is_empty() {
        return String::from(QUEUE_NO_SONGS);
    }
    description
}

/// One line of "Up next", before it is rendered.
pub(super) struct QueueLine {
    pub(super) number: usize,
    pub(super) label: TrackLabel,
    /// Still resolving: "loading…" stands where its length would.
    pub(super) pending: bool,
    pub(super) requester: UserId,
}

impl QueueLine {
    /// `3. [**title**](url) • 4:33 • <@id>`, or the title alone when
    /// `linked` is false. No brackets around the requester: autoplay's is
    /// already "(auto)".
    fn line(&self, linked: bool) -> String {
        let label = if linked {
            self.label.clone()
        } else {
            TrackLabel {
                url: None,
                ..self.label.clone()
            }
        };
        format!(
            "{}. {} • {}\n",
            self.number,
            track_text(&label, self.pending),
            requesting_user_to_string(&self.requester.to_ref()),
        )
    }
}

/// A page of "Up next" that fits one embed field.
///
/// 🔑 Discord rejects a field over 1024 characters, and with it the whole
/// `/queue` reply. Six SoundCloud-length links are enough to pass it. Links
/// are dropped from the last line up until the page fits, so every track on
/// the page is still listed, by title; a cut line would be a cut link. A page
/// of title-only lines always fits (six at the 60-character title cap, fully
/// escaped, are about 1000), so dropping whole lines is only a last resort.
pub(super) fn fit_page(entries: &[QueueLine]) -> String {
    let mut linked = vec![true; entries.len()];
    let render = |linked: &[bool]| -> String {
        entries
            .iter()
            .zip(linked)
            .map(|(entry, &linked)| entry.line(linked))
            .collect()
    };
    let mut page = render(&linked);
    for i in (0..entries.len()).rev() {
        if page.chars().count() <= FIELD_MAX {
            break;
        }
        linked[i] = false;
        page = render(&linked);
    }
    // The last resort: whole lines from the end.
    while page.chars().count() > FIELD_MAX {
        let Some(cut) = page.trim_end_matches('\n').rfind('\n') else {
            page.clear();
            break;
        };
        page.truncate(cut + 1);
    }
    page
}

/// A queued track: `[**title**](url) • 4:33`. The link and the length are
/// each left out when unknown; a length is never `00:00`. A `pending` track
/// has no length yet and says so.
pub(super) fn track_text(label: &TrackLabel, pending: bool) -> String {
    let length = if pending {
        Some(PROGRESS_LOADING.to_owned())
    } else {
        duration_text(label.duration)
    };
    format!(
        "{}{}",
        label.linked(INLINE_TITLE_MAX),
        length.map(|d| format!(" • {d}")).unwrap_or_default(),
    )
}

/// Creates a queue embed.
pub async fn create_queue_embed(tracks: &[QueueEntry], page: usize) -> Card {
    let (description, thumbnail) = if let Some(first) = tracks.first() {
        let metadata = first.meta.clone().unwrap_or_default();
        // Only a web URL: an empty or relative one is left out, not logged.
        let thumbnail = http_url(metadata.thumbnail.as_deref());
        let label = TrackLabel::from_metadata(&metadata);
        let mut description = track_text(&label, first.pending);
        if description.chars().count() > FIELD_MAX {
            // As in "Up next": the title alone, never a cut link.
            description = track_text(&TrackLabel { url: None, ..label }, first.pending);
        }
        (description, thumbnail)
    } else {
        (QUEUE_NOTHING_IS_PLAYING.to_string(), None)
    };

    Card {
        thumbnail: thumbnail.map(|t| t.to_string()),
        fields: vec![
            Field {
                name: QUEUE_NOW_PLAYING.to_owned(),
                value: description,
                inline: false,
            },
            Field {
                name: QUEUE_UP_NEXT.to_owned(),
                value: create_queue_page(tracks, page).await,
                inline: false,
            },
        ],
        footer: Some(Footer {
            text: format!(
                "{} {} {} {}",
                QUEUE_PAGE,
                page + 1,
                QUEUE_PAGE_OF,
                calculate_num_pages(tracks),
            ),
            icon_url: None,
        }),
        ..Card::default()
    }
}

// ------ NOW PLAYING ------ //
// This is probably the message that the user sees //
// the most from the bot.                         //

/// The card, and the track's `(paused, looping)` read from the same
/// `playback` (`(false, false)` when it did not answer).
fn read_card(track: &QueueEntry, playback: Option<Playback>) -> (NowPlayingCard, (bool, bool)) {
    let metadata = track.meta.clone().unwrap_or_default();
    let requester = track.requester_id().map(|u| u.to_ref());
    let label = TrackLabel::from_metadata(&metadata);
    let progress = if track.pending {
        Progress::Loading
    } else {
        progress_of(playback.as_ref(), label.duration)
    };
    let flags = crate::music::remote::flags_of_playback(playback.as_ref());
    (
        NowPlayingCard {
            label,
            thumbnail: metadata.thumbnail,
            requester,
            progress,
            rows: Vec::new(),
        },
        flags,
    )
}

/// Read everything the now-playing card shows from a track, for a reply or a
/// DM (no buttons). Nothing here panics or hangs: missing metadata is an empty
/// card, and a `playback` of `None` (an offline call, a dying driver that did
/// not answer in time) reads as "just started".
pub fn now_playing_card(track: &QueueEntry, playback: Option<Playback>) -> NowPlayingCard {
    read_card(track, playback).0
}

/// The status message's card: the same, with the buttons for `guild`. With no
/// `playback`, they show their defaults (Pause, repeat off).
pub fn now_playing_status_card(
    track: &QueueEntry,
    playback: Option<Playback>,
    guild: GuildId,
) -> NowPlayingCard {
    let (mut card, (paused, looping)) = read_card(track, playback);
    card.rows = crate::messaging::buttons::Controls {
        guild: guild.to_ref(),
        track: track.id,
        paused,
        looping,
    }
    .rows();
    card
}

/// Where a track is, from its playback; `None` (no answer within the bound)
/// reads as "just started". Paused wins over repeat: a paused track shows
/// where it stopped either way.
fn progress_of(info: Option<&Playback>, duration: Option<Duration>) -> Progress {
    match info {
        Some(i) if i.paused => Progress::Paused {
            position: Some(i.position),
        },
        Some(i) if i.looping => Progress::Repeating { duration },
        Some(i) => Progress::Playing {
            position: i.position,
            duration,
        },
        None => Progress::Playing {
            position: Duration::ZERO,
            duration,
        },
    }
}

// ---------------------- Lyrics ---------------------------- //

/// Creates a lyrics embed for the given track.
pub async fn create_lyrics_embed_old(track: String, artists: String, lyric: String) -> Card {
    Card {
        title: Some(track),
        description: Some(lyric),
        author: Some(Author {
            name: artists,
            url: None,
            icon_url: None,
        }),
        ..Card::default()
    }
}
/// The author line of a lyrics embed, cut to the 255 bytes a
/// `FixedString<u8>` holds, on a character boundary. lyric_finder can credit a
/// song to dozens of artists; `from_str(..).expect` panicked on that, and the
/// command never answered.
fn lyrics_author(artists: &str) -> FixedString<u8> {
    FixedString::from_str_trunc(artists)
}

/// Creates a paging embed for the lyrics of a song.
pub async fn create_lyrics_embed(
    ctx: CrackContext<'_>,
    lyric_res: LyricResult,
) -> Result<(), CrackedError> {
    let (track, artists, lyric) = match lyric_res {
        LyricResult::Some {
            track,
            artists,
            lyric,
        } => (track, artists, lyric),
        LyricResult::None => (
            UNKNOWN.to_string(),
            UNKNOWN.to_string(),
            "No lyrics found!".to_string(),
        ),
    };

    create_paged_embed(
        ctx,
        lyrics_author(&artists),
        track,
        lyric,
        DEFAULT_LYRICS_PAGE_SIZE,
        PagedStyle::default(),
    )
    .await
}

// ---------------------- Navigation Buttons ---------------------------- //

/// Builds a single navigation button for the queue.
pub fn create_single_nav_btn(label: &str, is_disabled: bool) -> Button {
    Button {
        id: label.to_ascii_lowercase(),
        label: Some(label.to_owned()),
        emoji: None,
        style: ButtonStyle::Primary,
        disabled: is_disabled,
    }
}

/// Builds the four navigation buttons for the queue.
pub fn create_nav_btns(page: usize, num_pages: usize) -> Vec<Row> {
    let (cant_left, cant_right) = (page < 1, page >= num_pages - 1);
    vec![Row::Buttons(vec![
        create_single_nav_btn("<<", cant_left),
        create_single_nav_btn("<", cant_left),
        create_single_nav_btn(">", cant_right),
        create_single_nav_btn(">>", cant_right),
    ])]
}

/// The queue message's buttons. Full: the four paging buttons and `collapse`
/// (five is Discord's limit for a row). Collapsed: `expand` alone. Each id says
/// what its press leads to (see `queue_panel`); the neighbouring pages
/// saturate at 0 and are clamped to the queue when pressed.
pub fn create_queue_btns(form: QueueForm, page: usize, num_pages: usize) -> Vec<Row> {
    let button = |label: &str, press: QueuePress, style: ButtonStyle, disabled: bool| Button {
        id: press.id(),
        label: Some(label.to_owned()),
        emoji: None,
        style,
        disabled,
    };
    let toggle =
        |label: &str, press: QueuePress| button(label, press, ButtonStyle::Secondary, false);
    match form {
        QueueForm::Full => {
            let (cant_left, cant_right) = (page < 1, page >= num_pages.saturating_sub(1));
            let nav = |label: &str, press: QueuePress, disabled: bool| {
                button(label, press, ButtonStyle::Primary, disabled)
            };
            vec![Row::Buttons(vec![
                nav("<<", QueuePress::First, cant_left),
                nav("<", QueuePress::Prev(page.saturating_sub(1)), cant_left),
                nav(">", QueuePress::Next(page.saturating_add(1)), cant_right),
                nav(">>", QueuePress::Last, cant_right),
                toggle(QUEUE_COLLAPSE, QueuePress::Collapse(page)),
            ])]
        },
        QueueForm::Collapsed => vec![Row::Buttons(vec![toggle(
            QUEUE_EXPAND,
            QueuePress::Expand(page),
        )])],
    }
}

// -------- Search Results -------- //

/// The search results reply: a line of text, then one embed per hit, in
/// order.
#[must_use]
pub fn create_search_results_reply(results: Vec<Card>) -> Rendered {
    Rendered::text("Search results:").with_cards(results)
}
/// The card for a query that could not be parsed.
fn search_failed_card() -> Card {
    Card {
        description: Some(format!(
            "{}",
            CrackedError::Other("Something went wrong while parsing your query!")
        )),
        footer: Some(Footer {
            text: "Search failed!".to_owned(),
            icon_url: None,
        }),
        ..Card::default()
    }
}

/// The card for a search with no query.
fn no_query_card() -> Card {
    Card {
        description: Some(format!("{}", CrackedError::Other("No query provided!"))),
        footer: Some(Footer {
            text: "No query provided!".to_owned(),
            icon_url: None,
        }),
        ..Card::default()
    }
}

/// Sends a message to the user indicating that the search failed.
pub async fn send_search_failed(ctx: &CrackContext<'_>) -> Result<(), CrackedError> {
    let _guild_id = ctx.guild_id().unwrap();
    let _msg = send_embed_response_poise(*ctx, search_failed_card()).await?;
    //ctx.data().add_msg_to_cache(guild_id, msg).await;
    Ok(())
}

/// Sends a message to the user indicating that no query was provided.
pub async fn send_no_query_provided(ctx: &CrackContext<'_>) -> Result<(), CrackedError> {
    send_embed_response_poise(*ctx, no_query_card()).await?;
    Ok(())
}

/// Sends the searching message after a play command is sent.
pub async fn send_search_message<'ctx>(
    ctx: &'ctx CrackContext<'_>,
) -> CrackedResult<ReplyHandle<'ctx>> {
    send_search_message_as(ctx, false).await
}

/// The "searching…" reply, ephemeral when `ephemeral` is set.
pub async fn send_search_message_as<'ctx>(
    ctx: &'ctx CrackContext<'_>,
    ephemeral: bool,
) -> CrackedResult<ReplyHandle<'ctx>> {
    let msg = crate::utils::send_embed_response_poise_as(*ctx, searching_card(), ephemeral).await?;
    Ok(msg)
}

/// The "searching…" notice.
fn searching_card() -> Card {
    Card {
        description: Some(format!("{}", CrackedMessage::Search)),
        ..Card::default()
    }
}

/// Send the search results to the user.
pub async fn create_search_response<'ctx>(
    ctx: &'ctx CrackContext<'_>,
    guild_id: GuildId,
    user_id: UserId,
    query: String,
    res: Vec<AuxMetadata>,
) -> Result<ReplyHandle<'ctx>, CrackedError> {
    let author = ctx
        .author_member()
        .await
        .ok_or(CrackedError::AuthorNotFound)?;
    let name = author.mention().to_string();

    let now_time_str = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let fields = build_embed_fields(res).await;
    let card = search_response_card(&name, &query, user_id, guild_id, &now_time_str, fields);

    send_embed_response_poise(*ctx, card).await
}

/// The search results listing: the asker, the query, one field per hit.
fn search_response_card(
    name: &str,
    query: &str,
    user_id: UserId,
    guild_id: GuildId,
    now_time_str: &str,
    fields: Vec<Field>,
) -> Card {
    Card {
        title: Some(format!("Search results for: {}", query)),
        author: Some(Author {
            name: name.to_owned(),
            url: None,
            icon_url: None,
        }),
        fields,
        footer: Some(Footer {
            text: format!("{} * {} * {}", user_id, guild_id, now_time_str),
            icon_url: None,
        }),
        ..Card::default()
    }
}

// ---------------------- Joining Channel ---------------------------- //

use crate::poise_ext::PoiseContextExt;
/// Sends a message to the user indicating that the search failed.
pub async fn send_joining_channel<'ctx>(
    ctx: &'ctx CrackContext<'_>,
    channel_id: GenericChannelId,
) -> Result<ReplyHandle<'ctx>, Error> {
    let msg = CrackedMessage::Summon {
        room: channel_id.to_ref(),
    };
    let params = SendMessageParams::new(msg).with_channel(channel_id);

    ctx.send_message(params).await.map_err(Into::into)
}

// ---------------------- Most Generic Message Function ---------------//

/// One field per search hit: `[title]`, then `(link) - 3:45`. The length
/// reads as in every music message, and is left out when unknown.
async fn build_embed_fields(elems: Vec<AuxMetadata>) -> Vec<Field> {
    tracing::warn!("num elems: {:?}", elems.len());
    let mut fields = vec![];
    for elem in elems.into_iter() {
        let title = elem.title.unwrap_or_default();
        let link = elem.source_url.unwrap_or_default();
        let value = match duration_text(elem.duration) {
            Some(length) => format!("({link}) - {length}"),
            None => format!("({link})"),
        };
        fields.push(Field {
            name: format!("[{}]", title),
            value,
            inline: true,
        });
    }
    fields
}

#[cfg(test)]
mod test {
    use super::{create_queue_embed, now_playing_card};
    use crate::music::audit::{Actor, BotReason};
    use crate::music::ops::test_support::*;
    use crate::music::queue::*;
    use crate::music::PlaybackOwner;
    use crack_music::music::player::PlaySource;
    use crack_music::music::view::Requester;
    use crack_testing::ResolvedTrack;
    use crack_types::{NewAuxMetadata, QueryType};
    use serenity::all::UserId;
    use songbird::input::AuxMetadata;
    use std::time::Duration;

    use super::discord;
    use crate::messaging::discord::ToDiscord;
    /// Every hit is in the one reply, in order, under its line of text.
    #[test]
    fn search_results_are_one_reply_with_every_hit_in_order() {
        let titled = |t: &str| super::Card {
            title: Some(t.to_owned()),
            ..super::Card::default()
        };
        let out = super::create_search_results_reply(vec![
            titled("(1)[a]"),
            titled("(2)[b]"),
            titled("(3)[c]"),
        ]);
        assert_eq!(out.content.as_deref(), Some("Search results:"));
        let v = serde_json::to_value(out.to_message()).unwrap();
        let titles: Vec<&str> = v["embeds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["(1)[a]", "(2)[b]", "(3)[c]"]);
    }

    /// `get_info` never answers on an offline call; the card must still come
    /// back, as "just started", within the bound.
    #[tokio::test]
    async fn a_driver_that_never_answers_does_not_hang_the_card() {
        use super::now_playing_card;
        use crate::messaging::format::Progress;
        use std::time::Duration;
        let (data, _ids, _rx) = crate::music::ops::test_support::queue_of(1).await;
        let queue = data.queues.get(crate::music::ops::test_support::GUILD);
        let entry = queue.entries()[0].clone();
        let card = tokio::time::timeout(Duration::from_secs(5), async {
            now_playing_card(&entry, queue.playback().await)
        })
        .await
        .expect("now_playing_card outlived its bound");
        assert_eq!(card.label.title.as_deref(), Some("t0"));
        assert!(
            matches!(card.progress, Progress::Playing { position, .. } if position == Duration::ZERO)
        );
    }

    /// Plan 2026-10-07-now-playing-buttons, Review Focus 5: a stalled driver still gets its buttons, at their defaults
    /// (Pause, repeat off), for the playing track, within the bound.
    #[tokio::test]
    async fn the_status_card_of_a_stalled_driver_has_default_controls() {
        use super::now_playing_status_card;
        use crate::messaging::buttons::Controls;
        use crack_types::discord::ToRef;
        use std::time::Duration;
        let (data, ids, _rx) = crate::music::ops::test_support::queue_of(1).await;
        let queue = data.queues.get(crate::music::ops::test_support::GUILD);
        let entry = queue.entries()[0].clone();
        let guild = serenity::all::GuildId::new(1);
        let card = tokio::time::timeout(Duration::from_secs(5), async {
            now_playing_status_card(&entry, queue.playback().await, guild)
        })
        .await
        .expect("now_playing_status_card outlived its bound");
        assert_eq!(
            card.rows,
            Controls {
                guild: guild.to_ref(),
                track: ids[0],
                paused: false,
                looping: false
            }
            .rows()
        );
    }

    #[tokio::test]
    async fn a_reply_card_has_no_controls() {
        use super::now_playing_card;
        use std::time::Duration;
        let (data, _ids, _rx) = crate::music::ops::test_support::queue_of(1).await;
        let queue = data.queues.get(crate::music::ops::test_support::GUILD);
        let entry = queue.entries()[0].clone();
        let card = tokio::time::timeout(Duration::from_secs(5), async {
            now_playing_card(&entry, queue.playback().await)
        })
        .await
        .expect("bounded");
        assert_eq!(card.rows, Vec::new());
    }

    fn state(paused: bool, looping: bool) -> crack_music::music::view::Playback {
        crack_music::music::view::Playback {
            position: std::time::Duration::from_secs(72),
            play_time: std::time::Duration::ZERO,
            playing: !paused,
            paused,
            looping,
        }
    }

    /// Ruling R9: the card reads repeat from the same bounded `get_info`
    /// answer as pause. A track looping forever has no end time; a finite
    /// repeat count (`Finite(n)`) is an ordinary track, as the bot only ever
    /// sets `Infinite` or `Finite(0)`; pause wins over repeat.
    #[test]
    fn the_card_reads_pause_and_repeat_from_the_track_state() {
        use super::progress_of;
        use crate::messaging::format::Progress;
        use std::time::Duration;
        let len = Some(Duration::from_secs(273));

        assert_eq!(
            progress_of(Some(&state(false, true)), len),
            Progress::Repeating { duration: len },
        );
        assert_eq!(
            progress_of(Some(&state(false, false)), len),
            Progress::Playing {
                position: Duration::from_secs(72),
                duration: len
            }
        );
        assert_eq!(
            progress_of(Some(&state(true, true)), len),
            Progress::Paused {
                position: Some(Duration::from_secs(72))
            }
        );
        assert_eq!(
            progress_of(None, len),
            Progress::Playing {
                position: Duration::ZERO,
                duration: len
            }
        );
    }

    /// An offline guild queued with `(title, requester)` tracks in order;
    /// `None` is an autoplayed track.
    async fn queue_of(tracks: &[(&str, Option<u64>)]) -> Vec<crack_music::music::view::QueueEntry> {
        let tracks: Vec<_> = tracks
            .iter()
            .map(|(title, requester)| {
                let metadata = songbird::input::AuxMetadata {
                    title: Some((*title).to_owned()),
                    ..Default::default()
                };
                (metadata, *requester)
            })
            .collect();
        queue_with(tracks).await
    }

    /// [`queue_of`], with whole metadata: links, lengths, thumbnails.
    async fn queue_with(
        tracks: Vec<(songbird::input::AuxMetadata, Option<u64>)>,
    ) -> Vec<crack_music::music::view::QueueEntry> {
        use crate::music::queue::{enqueue_playing_back, new_track};
        use crate::music::PlaybackOwner;
        use crate::{Data, DataInner};
        use crack_music::music::player::PlaySource;
        use serenity::model::id::{GuildId, UserId};

        let guild = GuildId::new(1);
        let data = Data(std::sync::Arc::new(DataInner::default()));
        let guard = data
            .lock_queue(
                guild,
                PlaybackOwner::Free,
                crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
            )
            .await
            .unwrap();
        for (metadata, requester) in tracks {
            let source = PlaySource::url("https://example.invalid/queued");
            let track = new_track(source, Some(metadata), requester.map(UserId::new));
            enqueue_playing_back(&guard, track, None).await;
        }
        data.queue(guild).entries()
    }

    /// "Up next" is what plays after the current track. It once started from
    /// the current track itself, so a one-song queue listed that song twice.
    #[tokio::test]
    async fn up_next_lists_only_the_tracks_after_the_one_playing() {
        let tracks = queue_of(&[("I Had It All", None), ("The Old Dun Cow", Some(9))]).await;

        let page = super::create_queue_page(&tracks, 0).await;

        assert!(page.starts_with("1. **The Old Dun Cow**"), "{page}");
        assert!(!page.contains("I Had It All"), "{page}");
    }

    /// `calculate_num_pages` already counts only what is up next; page two has
    /// to carry on where page one stopped.
    #[tokio::test]
    async fn the_second_up_next_page_carries_on_from_the_first() {
        let titles: Vec<String> = (0..8).map(|i| format!("Track {i}")).collect();
        let queued: Vec<(&str, Option<u64>)> = titles.iter().map(|t| (t.as_str(), None)).collect();
        let tracks = queue_of(&queued).await;

        let page = super::create_queue_page(&tracks, 1).await;

        assert!(page.starts_with("7. **Track 7**"), "{page}");
        assert_eq!(crate::utils::calculate_num_pages(&tracks), 2);
    }

    #[tokio::test]
    async fn up_next_with_nothing_after_the_playing_track_says_so() {
        let tracks = queue_of(&[("I Had It All", None)]).await;

        let page = super::create_queue_page(&tracks, 0).await;

        assert_eq!(page, crate::messaging::messages::QUEUE_NO_SONGS);
    }

    /// `requesting_user_to_string` already brackets autoplay as "(auto)"; the
    /// queue line bracketed it again.
    #[tokio::test]
    async fn an_autoplayed_track_is_credited_in_one_pair_of_brackets() {
        let tracks = queue_of(&[("I Had It All", None), ("I Had It All", None)]).await;

        let page = super::create_queue_page(&tracks, 0).await;

        assert!(page.contains("(auto)"), "{page}");
        assert!(!page.contains("((auto))"), "{page}");
    }

    /// A track nothing resolved: no title, no link, no duration. It reads
    /// `(untitled)`, links nowhere, and never claims to be 00:00 long.
    #[tokio::test]
    async fn an_untitled_track_without_link_or_duration_has_a_plain_line() {
        let tracks = queue_of(&[("Playing", None), ("", Some(9))]).await;

        let page = super::create_queue_page(&tracks, 0).await;

        assert_eq!(page, "1. **(untitled)** • <@9>\n");
        assert!(!page.contains("00:00"), "{page}");
    }

    /// A place still resolving reads as its title and "loading…" where the
    /// length goes, in "Up next" and on the "Now playing" line.
    #[tokio::test]
    async fn a_pending_line_says_loading() {
        use crack_music::music::view::Requester;
        let pending = |title: &str| crack_music::music::view::QueueEntry {
            pending: true,
            ..crack_music::music::view::QueueEntry::new(
                uuid::Uuid::new_v4(),
                Some(songbird::input::AuxMetadata {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                Some(Requester::User(serenity::model::id::UserId::new(9))),
            )
        };
        let tracks = vec![pending("Front label"), pending("Queued label")];

        let page = super::create_queue_page(&tracks, 0).await;
        assert_eq!(page, "1. **Queued label** • loading… • <@9>\n");

        let embed = super::create_queue_embed(&tracks, 0).await;
        let wire = serde_json::to_string(&super::discord::embed(&embed)).unwrap();
        assert!(wire.contains("**Front label** • loading…"), "{wire}");
    }

    /// The queue title is third-party text: escaped, not trusted as markdown.
    #[tokio::test]
    async fn a_queue_line_escapes_its_title() {
        let tracks = queue_of(&[("Playing", None), ("a*b", Some(9))]).await;

        let page = super::create_queue_page(&tracks, 0).await;

        assert!(page.contains("**a\\*b**"), "{page}");
    }

    /// The "Now playing" line follows the same rules as the lines below it.
    #[tokio::test]
    async fn an_unknown_now_playing_track_is_untitled_and_has_no_duration() {
        let tracks = queue_of(&[("", None)]).await;

        let embed = super::create_queue_embed(&tracks, 0).await;

        let wire = serde_json::to_string(&super::discord::embed(&embed)).unwrap();
        assert!(wire.contains("**(untitled)**"), "{wire}");
        assert!(!wire.contains("00:00"), "{wire}");
    }

    /// A track with a link, a length and a requester, as SoundCloud gives
    /// them: a 60-character title and a 90-character link.
    fn long_entry(i: usize) -> (songbird::input::AuxMetadata, Option<u64>) {
        let title = format!("{i} {}", "Extended Club Mix ".repeat(4));
        let title: String = title.chars().take(60).collect();
        let url = format!("https://soundcloud.com/artist-number-{i}/");
        let url = format!("{url}{}", "a".repeat(90 - url.len()));
        assert_eq!((title.chars().count(), url.len()), (60, 90));
        let metadata = songbird::input::AuxMetadata {
            title: Some(title),
            source_url: Some(url),
            duration: Some(std::time::Duration::from_secs(225)),
            ..Default::default()
        };
        (metadata, Some(123_456_789_012_345_678))
    }

    /// 🔑 Six such lines are ~1160 characters, and Discord rejects a field
    /// over 1024 -- and with it the whole `/queue` reply. Every track on the
    /// page is still listed: links are dropped from the last line up until
    /// the page fits, and nothing is cut mid-link.
    #[tokio::test]
    async fn up_next_keeps_every_track_and_drops_links_from_the_end() {
        let tracks = queue_with((0..7).map(long_entry).collect()).await;

        let page = super::create_queue_page(&tracks, 0).await;

        assert!(page.chars().count() <= super::FIELD_MAX, "{page}");
        let lines: Vec<&str> = page.lines().collect();
        assert_eq!(lines.len(), 6, "every track on the page is listed: {page}");
        let linked: Vec<bool> = lines
            .iter()
            .enumerate()
            .map(|(i, line)| {
                line.contains(&format!("https://soundcloud.com/artist-number-{}/", i + 1))
            })
            .collect();
        // The earliest keep their links; the last lose them first.
        assert_eq!(linked, vec![true, true, true, true, false, false], "{page}");
        for (i, line) in lines.iter().enumerate() {
            assert!(line.starts_with(&format!("{}. ", i + 1)), "{line}");
            assert!(line.ends_with(" • 3:45 • <@123456789012345678>"), "{line}");
        }
        assert!(lines[5].starts_with("6. **6 Extended"), "{}", lines[5]);
    }

    /// A link too long to fit a field even alone is left off, so the track
    /// is still listed (by title) instead of the page reading as empty.
    #[tokio::test]
    async fn a_link_too_long_for_any_field_is_left_off() {
        let huge = format!("https://example.com/{}", "a".repeat(1100));
        let entry = |title: &str| {
            let metadata = songbird::input::AuxMetadata {
                title: Some(title.to_owned()),
                source_url: Some(huge.clone()),
                ..Default::default()
            };
            (metadata, Some(9))
        };
        let tracks = queue_with(vec![entry("Playing"), entry("Next")]).await;

        assert_eq!(
            super::create_queue_page(&tracks, 0).await,
            "1. **Next** • <@9>\n"
        );
        let embed = serde_json::to_value(super::discord::embed(
            &super::create_queue_embed(&tracks, 0).await,
        ))
        .unwrap();
        assert_eq!(embed["fields"][0]["value"], "**Playing**");
    }

    /// Only a web URL becomes the thumbnail: an empty one was parsed, logged
    /// as `RelativeUrlWithoutBase` at error level, and sent as `""`.
    #[tokio::test]
    async fn the_queue_thumbnail_is_set_only_from_a_web_url() {
        for (thumbnail, want) in [
            (
                Some("https://i.ytimg.com/a.jpg"),
                Some("https://i.ytimg.com/a.jpg"),
            ),
            (Some(""), None),
            (Some("/vi/x/hq.jpg"), None),
            (Some("javascript:alert(1)"), None),
            (None, None),
        ] {
            let metadata = songbird::input::AuxMetadata {
                title: Some("Playing".into()),
                thumbnail: thumbnail.map(str::to_owned),
                ..Default::default()
            };
            let tracks = queue_with(vec![(metadata, None)]).await;
            let embed = serde_json::to_value(super::discord::embed(
                &super::create_queue_embed(&tracks, 0).await,
            ))
            .unwrap();
            assert_eq!(
                embed.get("thumbnail").and_then(|t| t["url"].as_str()),
                want,
                "{thumbnail:?}: {embed}"
            );
        }
    }

    /// A search hit's length reads `m:ss` (it read `00:03:45`), and an
    /// unknown one is left out (it read `00:00:00`).
    #[tokio::test]
    async fn a_search_hit_shows_its_length_as_m_ss_or_not_at_all() {
        let hit = |secs: Option<u64>| songbird::input::AuxMetadata {
            title: Some("Song".into()),
            source_url: Some("https://youtu.be/x".into()),
            duration: secs.map(std::time::Duration::from_secs),
            ..Default::default()
        };
        let fields = super::build_embed_fields(vec![hit(Some(225)), hit(None)]).await;
        let values: Vec<&str> = fields.iter().map(|f| f.value.as_str()).collect();
        assert_eq!(
            values,
            ["(https://youtu.be/x) - 3:45", "(https://youtu.be/x)"]
        );
    }

    #[test]
    fn test_requesting_user_to_string() {
        use super::requesting_user_to_string;
        use crack_types::discord::ToRef;
        use serenity::model::id::UserId;

        assert_eq!(
            requesting_user_to_string(&UserId::new(1).to_ref()),
            "(auto)"
        );
        assert_eq!(requesting_user_to_string(&UserId::new(2).to_ref()), "<@2>");
    }

    /// 🪤 Measured on production v0.11.0: lyric_finder credited a song to
    /// dozens of artists, far past the 255 bytes a `FixedString<u8>` holds,
    /// and `from_str(..).expect("wtf?")` panicked -- Discord showed "The
    /// application did not respond".
    #[test]
    fn a_lyrics_credit_too_long_for_an_embed_author_is_cut_short_not_a_panic() {
        use super::lyrics_author;

        let credit = format!(
            "Lyrical Lemonade (Ft. {})",
            "Aesthetic (Rapper), ".repeat(20)
        );
        assert!(credit.len() > 255, "the fixture must be over the limit");
        assert_eq!(lyrics_author(&credit).as_str(), &credit[..255]);

        // Two bytes a char: byte 255 would split one, so the cut lands at 254.
        let accents = "é".repeat(200);
        assert_eq!(lyrics_author(&accents).as_str(), "é".repeat(127));

        assert_eq!(lyrics_author("The Offspring").as_str(), "The Offspring");
    }

    #[tokio::test]
    async fn test_build_log_embed() {
        let title = "title";
        let description = "description";
        let avatar_url = "avatar_url";
        let embed = super::build_log_embed(title, description, avatar_url).await;
        assert!(embed.is_ok());
        let embed = embed.unwrap();
        assert_eq!(embed.title.as_deref(), Some(title));
        assert_eq!(embed.description.as_deref(), Some(description));
        assert_eq!(embed.thumbnail.as_deref(), Some(avatar_url));
        // `YYYY-MM-DD HH:MM:SS`
        assert_eq!(embed.footer.map(|f| f.text.len()), Some(19));
    }

    #[tokio::test]
    async fn test_build_log_embed_thumb() {
        let card =
            super::build_log_embed_thumb("guild", "title", "42", "description", "avatar_url")
                .await
                .unwrap();
        let author = card.author.unwrap();
        assert_eq!(author.name, "title");
        assert_eq!(author.icon_url.as_deref(), Some("avatar_url"));
        assert_eq!(card.description.as_deref(), Some("description"));
        let footer = card.footer.unwrap().text;
        let stamp = footer.strip_prefix("guild | 42 | ").expect(&footer);
        // `YYYY-MM-DD HH:MM:SS`
        assert_eq!(stamp.len(), 19, "{footer}");
    }

    fn wire<T: serde::Serialize>(t: &T) -> String {
        serde_json::to_string(t).unwrap()
    }

    #[tokio::test]
    async fn the_queue_card_renders_as_before() {
        let entry = |t: &str, thumb: Option<&str>, requester| {
            (
                songbird::input::AuxMetadata {
                    title: Some(t.into()),
                    thumbnail: thumb.map(str::to_owned),
                    source_url: Some("https://youtu.be/x".into()),
                    duration: Some(std::time::Duration::from_secs(225)),
                    ..Default::default()
                },
                requester,
            )
        };
        let tracks = queue_with(vec![
            entry("Playing", Some("https://i.ytimg.com/a.jpg"), None),
            entry("Next", None, Some(9)),
            entry("Third", None, Some(9)),
        ])
        .await;
        assert_eq!(
            wire(&discord::embed(
                &super::create_queue_embed(&tracks, 0).await
            )),
            r#"{"type":"rich","footer":{"text":"Page 1 of 1","icon_url":null},"thumbnail":{"url":"https://i.ytimg.com/a.jpg","description":null},"fields":[{"name":"🔊 Now playing","value":"[**Playing**](https://youtu.be/x) • 3:45","inline":false},{"name":"⌛ Up next","value":"1. [**Next**](https://youtu.be/x) • 3:45 • <@9>\n2. [**Third**](https://youtu.be/x) • 3:45 • <@9>\n","inline":false}]}"#
        );
        let empty = queue_with(vec![]).await;
        assert_eq!(
            wire(&discord::embed(&super::create_queue_embed(&empty, 0).await)),
            r#"{"type":"rich","footer":{"text":"Page 1 of 1","icon_url":null},"fields":[{"name":"🔊 Now playing","value":"Nothing is playing!","inline":false},{"name":"⌛ Up next","value":"There's no songs up next!","inline":false}]}"#
        );
    }

    #[test]
    fn the_nav_buttons_render_as_before() {
        let nav = |page, pages| wire(&discord::action_rows(&super::create_nav_btns(page, pages)));
        assert_eq!(
            nav(0, 3),
            r#"[{"type":1,"components":[{"style":1,"type":2,"custom_id":"<<","label":"<<","disabled":true},{"style":1,"type":2,"custom_id":"<","label":"<","disabled":true},{"style":1,"type":2,"custom_id":">","label":">","disabled":false},{"style":1,"type":2,"custom_id":">>","label":">>","disabled":false}]}]"#
        );
        assert_eq!(
            nav(1, 3),
            r#"[{"type":1,"components":[{"style":1,"type":2,"custom_id":"<<","label":"<<","disabled":false},{"style":1,"type":2,"custom_id":"<","label":"<","disabled":false},{"style":1,"type":2,"custom_id":">","label":">","disabled":false},{"style":1,"type":2,"custom_id":">>","label":">>","disabled":false}]}]"#
        );
        assert_eq!(
            nav(2, 3),
            r#"[{"type":1,"components":[{"style":1,"type":2,"custom_id":"<<","label":"<<","disabled":false},{"style":1,"type":2,"custom_id":"<","label":"<","disabled":false},{"style":1,"type":2,"custom_id":">","label":">","disabled":true},{"style":1,"type":2,"custom_id":">>","label":">>","disabled":true}]}]"#
        );
        assert_eq!(
            nav(0, 1),
            r#"[{"type":1,"components":[{"style":1,"type":2,"custom_id":"<<","label":"<<","disabled":true},{"style":1,"type":2,"custom_id":"<","label":"<","disabled":true},{"style":1,"type":2,"custom_id":">","label":">","disabled":true},{"style":1,"type":2,"custom_id":">>","label":">>","disabled":true}]}]"#
        );
    }

    #[test]
    fn the_search_results_reply_renders_as_before() {
        let titled = |t: &str| super::Card {
            title: Some(t.to_owned()),
            ..super::Card::default()
        };
        let out = super::create_search_results_reply(vec![
            titled("(1)[a]"),
            titled("(2)[b]"),
            titled("(3)[c]"),
        ]);
        assert_eq!(
            wire(&out.to_message()),
            r#"{"content":"Search results:","tts":false,"embeds":[{"title":"(1)[a]","type":"rich"},{"title":"(2)[b]","type":"rich"},{"title":"(3)[c]","type":"rich"}],"allowed_mentions":{"parse":[],"users":[],"roles":[]},"components":[],"sticker_ids":[],"attachments":[],"enforce_nonce":false}"#
        );
    }

    #[test]
    fn the_log_cards_render_as_before() {
        let now = "2026-01-02 03:04:05".to_owned();
        assert_eq!(
            wire(&discord::embed(&super::log_thumb_card(
                "G",
                "Title",
                "42",
                "desc",
                "https://a/b.png",
                &now
            ))),
            r#"{"type":"rich","description":"desc","footer":{"text":"G | 42 | 2026-01-02 03:04:05","icon_url":null},"author":{"name":"Title","url":null,"icon_url":"https://a/b.png"}}"#
        );
        assert_eq!(
            wire(&discord::embed(&super::log_card(
                "T",
                "D",
                "https://a/b.png",
                now
            ))),
            r#"{"title":"T","type":"rich","description":"D","footer":{"text":"2026-01-02 03:04:05","icon_url":null},"thumbnail":{"url":"https://a/b.png","description":null}}"#
        );
    }

    #[test]
    fn the_search_notices_render_as_before() {
        assert_eq!(
            wire(&discord::embed(&super::search_failed_card())),
            r#"{"type":"rich","description":"Something went wrong while parsing your query!","footer":{"text":"Search failed!","icon_url":null}}"#
        );
        assert_eq!(
            wire(&discord::embed(&super::no_query_card())),
            r#"{"type":"rich","description":"No query provided!","footer":{"text":"No query provided!","icon_url":null}}"#
        );
        assert_eq!(
            wire(&discord::embed(&super::searching_card())),
            r#"{"type":"rich","description":"🔎 Searching..."}"#
        );
    }

    #[tokio::test]
    async fn the_search_response_card_renders_as_before() {
        let hit = |secs: Option<u64>| songbird::input::AuxMetadata {
            title: Some("Song".into()),
            source_url: Some("https://youtu.be/x".into()),
            duration: secs.map(std::time::Duration::from_secs),
            ..Default::default()
        };
        let fields = super::build_embed_fields(vec![hit(Some(225)), hit(None)]).await;
        let card = super::search_response_card(
            "<@3>",
            "q",
            serenity::all::UserId::new(3),
            serenity::all::GuildId::new(4),
            "2026-01-02 03:04:05",
            fields,
        );
        assert_eq!(
            wire(&discord::embed(&card)),
            r#"{"title":"Search results for: q","type":"rich","footer":{"text":"3 * 4 * 2026-01-02 03:04:05","icon_url":null},"author":{"name":"<@3>","url":null,"icon_url":null},"fields":[{"name":"[Song]","value":"(https://youtu.be/x) - 3:45","inline":true},{"name":"[Song]","value":"(https://youtu.be/x)","inline":true}]}"#
        );
    }

    #[tokio::test]
    async fn the_old_lyrics_card_renders_as_before() {
        assert_eq!(
            wire(&discord::embed(
                &super::create_lyrics_embed_old("Track".into(), "Artist".into(), "la la".into())
                    .await
            )),
            r#"{"title":"Track","type":"rich","description":"la la","author":{"name":"Artist","url":null,"icon_url":null}}"#
        );
    }

    /// Every way this crate queues a track, read back by everything that reads
    /// one: the queue embed, the now-playing embed and the requester. A panic
    /// here is a dead `/queue` or `/nowplaying` -- or, from the track-end
    /// handler, a dead event task.
    // Paused clock: `get_info` never answers on an offline call, so each read
    // waits out `TRACK_INFO_TIMEOUT`; paused, tokio skips straight to it.
    #[tokio::test(start_paused = true)]
    async fn every_way_a_track_is_queued_reads_back_without_a_panic() {
        let data = test_music_data();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
            .await
            .unwrap();
        let client = reqwest::Client::new();
        // Nothing listens on port 9, so a source that does get opened fails at
        // once instead of reaching the network.
        let resolved = || {
            ResolvedTrack::new(QueryType::VideoLink(
                "http://127.0.0.1:9/unreachable".to_owned(),
            ))
        };
        let file = || PlaySource::url("https://example.invalid/t");
        let ready = || TrackReadyData {
            source: file(),
            metadata: NewAuxMetadata(AuxMetadata::default()),
            user_id: None,
            username: None,
        };

        // The untitled track first: the queue embed takes its thumbnail from
        // the first track, and that read has to survive no metadata too.
        for resolved in [
            resolved(),
            resolved()
                .with_metadata(titled("Hit That"))
                .with_user_id(UserId::new(9)),
        ] {
            let track = build_track(&resolved, &client).expect("built");
            enqueue_playing_back(&guard, track, None).await;
        }
        let queue = data.queues.get(GUILD);
        let queued = queue.entries();
        let titled_track = &queued[1];
        assert_eq!(titled_track.title(), Some("Hit That"));
        assert_eq!(
            titled_track.requester,
            Some(Requester::User(UserId::new(9)))
        );
        queue_track_ready_front(&guard, ready())
            .await
            .expect("queued next");
        _queue_track_ready_back(&guard, ready())
            .await
            .expect("queued back");
        enqueue_input_back(&guard, file(), Some(titled("Want You Bad")), None).await;
        enqueue_input_back(&guard, file(), None, None).await;

        let entries = queue.entries();
        let _ = create_queue_embed(&entries, 0).await;
        for track in &entries {
            // The embed reads the metadata and the requester first, then asks
            // the driver for the play position, which an offline driver never
            // answers. A panic in the readers still fails this test; the wait
            // after them is cut short and ignored.
            let _ = tokio::time::timeout(Duration::from_millis(200), async {
                now_playing_card(track, queue.playback().await)
            })
            .await;
            track.requester.expect("a requester");
        }
    }
}
