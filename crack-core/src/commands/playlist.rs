//! `/playlist`: a member's own saved lists of songs. Every reply is the
//! caller's alone, so the commands are slash-only: a text command cannot be
//! answered privately.

use crate::commands::{cmd_check_music, voice_or_join_author};
use crate::config::note_command_failed;
use crate::db::playlist::{Added, ListName, Playlist, PlaylistSummary, SavedSong, Saver};
use crate::errors::CrackedError;
use crate::messaging::courier::{self, PoiseReplies, ReplySink};
use crate::messaging::format::{
    cap, clip, duration_text, escape, http_url, link_target, TrackLabel, INLINE_TITLE_MAX,
};
use crate::messaging::message::CrackedMessage;
use crate::messaging::messages::{
    playlist_added, playlist_added_many, playlist_all_there, playlist_already, playlist_changed,
    playlist_created, playlist_deleted, playlist_first_saved, playlist_left_out, playlist_load_cut,
    playlist_loaded, playlist_made_and_added, playlist_no_songs, playlist_no_such_song,
    playlist_removed, playlist_several_fit, playlist_taken, playlist_unknown, PLAYLISTS,
    PLAYLIST_NONE, PLAYLIST_NOTHING_FOUND, PLAYLIST_NOT_SPOTIFY, PLAYLIST_NO_LASTING_LINK,
    TRACK_UNTITLED,
};
use crate::messaging::render::RenderCx;
use crate::music::query::{spotify_query, ListingCap, ListingShortfall};
use crate::music::queue::{label_of, queue_keyword_list, say_list_end, tell_privately, PlayTrace};
use crate::poise_ext::ContextExt as _;
use crate::utils::{create_paged_embed, PagedStyle};
use crate::{Context, Data, Error};
use crack_metrics::ExpandSource;
use crack_music::intake::{classify, resolve, timed_expand, Limits, Request};
use crack_music::music::guild_queue::Place;
use crack_music::music::lookup::Lookup;
use crack_music::music::player::PlayLink;
use crack_music::music::resolver::{Job, Kind, RunError};
use crack_music::music::view::Requester;
use crack_testing::ResolvedTrack;
use crack_types::QueryType;
use poise::serenity_prelude::{
    AutocompleteChoice, CreateAutocompleteResponse, GuildId, ResolvedValue,
};
use songbird::input::AuxMetadata;
use sqlx::PgPool;

/// Discord's limits on autocomplete choices.
const CHOICES_MAX: usize = 25;
const CHOICE_CHARS_MAX: usize = 100;
const PAGE_SIZE: usize = 900;

/// Your saved lists of songs.
#[poise::command(
    category = "Music",
    slash_command,
    guild_only,
    subcommand_required,
    subcommands(
        "addto",
        "create",
        "delete",
        "get",
        "list",
        "loadspotify",
        "play",
        "remove"
    )
)]
pub async fn playlist(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Make an empty playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn create(
    ctx: Context<'_>,
    #[description = "Name of the new playlist"] name: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let name = ListName::parse(&name)?;
    let by = saver(ctx)?;
    match Playlist::create(&pool, &by, &name).await? {
        Some(list) => say(ctx, playlist_created(&list.name)).await,
        None => say(ctx, playlist_taken(name.as_str())).await,
    }
}

/// Add to a playlist: the playing song, a search, a link, or another list.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn addto(
    ctx: Context<'_>,
    #[description = "Playlist to add to; a new name makes one"]
    #[autocomplete = "autocomplete_list"]
    name: String,
    #[description = "A search, or a link to a song, album or playlist. Leave empty for the song that's playing"]
    song: Option<String>,
    #[description = "Another of your playlists, to add all its songs"]
    #[autocomplete = "autocomplete_list"]
    playlist: Option<String>,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let name = ListName::parse(&name)?;
    let given = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
    let (song, playlist) = (given(song), given(playlist));

    // The other list is read first: a wrong name should not wait for a search.
    let other = match &playlist {
        Some(other) => {
            let Some((list, songs)) = Playlist::songs(&pool, user_of(ctx), other).await? else {
                return say(ctx, playlist_unknown(other)).await;
            };
            if songs.is_empty() {
                return say(ctx, playlist_no_songs(&list.name)).await;
            }
            songs
        },
        None => Vec::new(),
    };
    let mut gathered = match &song {
        Some(text) => look_up(ctx, text.trim()).await?,
        None if playlist.is_none() => Gathered::playing(ctx)?,
        None => Gathered::default(),
    };
    gathered.songs.extend(other);
    save(ctx, &pool, &name, gathered).await
}

/// Show your playlists.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn list(ctx: Context<'_>) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let lists = Playlist::summaries(&pool, user_of(ctx)).await?;
    if lists.is_empty() {
        return say(ctx, PLAYLIST_NONE.to_owned()).await;
    }
    let lines: Vec<String> = lists.iter().map(list_line).collect();
    page(ctx, PLAYLISTS.to_owned(), lines.join("\n")).await
}

/// Show the songs in a playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn get(
    ctx: Context<'_>,
    #[description = "Playlist to show"]
    #[autocomplete = "autocomplete_list"]
    name: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let Some((list, songs)) = Playlist::songs(&pool, user_of(ctx), &name).await? else {
        return say(ctx, playlist_unknown(&name)).await;
    };
    if songs.is_empty() {
        return say(ctx, playlist_no_songs(&list.name)).await;
    }
    let title = escape(&cap(&list.name, CHOICE_CHARS_MAX));
    page(ctx, title, song_lines(&songs)).await
}

/// Take a song out of a playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn remove(
    ctx: Context<'_>,
    #[description = "Playlist to take a song out of"]
    #[autocomplete = "autocomplete_list"]
    name: String,
    #[description = "Its number in /playlist get, or words from its title or artist"]
    #[autocomplete = "autocomplete_song"]
    song: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let user = user_of(ctx);
    let Some((list, songs)) = Playlist::songs(&pool, user, &name).await? else {
        return say(ctx, playlist_unknown(&name)).await;
    };
    if songs.is_empty() {
        return say(ctx, playlist_no_songs(&list.name)).await;
    }
    let at = match pick(&songs, &song) {
        Pick::One(at) => at,
        Pick::Many(fits) => return say(ctx, playlist_several_fit(fits, &list.name)).await,
        Pick::None => return say(ctx, playlist_no_such_song(&list.name)).await,
    };
    let meant = &songs[at];
    let reply = if Playlist::remove(&pool, user, &name, at, meant).await? {
        playlist_removed(title_of(&meant.metadata()), &list.name)
    } else {
        playlist_changed(&list.name)
    };
    say(ctx, reply).await
}

/// Queue a playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn play(
    ctx: Context<'_>,
    #[description = "Playlist to queue"]
    #[autocomplete = "autocomplete_list"]
    name: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let guild = guild_of(ctx)?;
    let Some((list, mut songs)) = Playlist::songs(&pool, user_of(ctx), &name).await? else {
        return say(ctx, playlist_unknown(&name)).await;
    };
    let cut = ListingCap::apply(&mut songs, ctx.data().bot_settings.get_playlist_limit());
    let queries: Vec<QueryType> = songs
        .iter()
        .filter_map(|song| {
            let query = song.query();
            if query.is_none() {
                tracing::warn!("playlist {}: a song has no link or title, skipped", list.id);
            }
            query
        })
        .collect();
    if queries.is_empty() {
        return say(ctx, playlist_no_songs(&list.name)).await;
    }

    voice_or_join_author(ctx).await?;
    let idle = ctx.data().queue(guild).current().is_none();
    let queuing = CrackedMessage::PlaylistQueuing(escape(&list.name));
    let reply = courier::reply_as(ctx, queuing, true).await?;
    let mut trace = PlayTrace::default();
    let loaded = queue_keyword_list(ctx, queries, Place::Back, &reply, &mut trace).await;
    if let Err(err) = &loaded {
        // Kept from the framework, whose error reply would be public here.
        tracing::warn!("playlist {}: queuing failed: {err}", list.id);
        note_command_failed(&ctx.command().qualified_name);
    }
    let failed = loaded.err();
    let stop = failed.is_some();
    let notes = trace.notes.lines(ctx.data().rules.limit);
    // The songs are queued by now: a lost edit must not fail the command.
    if let Err(err) = say_list_end(&PoiseReplies(ctx), &reply, trace.list.as_ref(), failed).await {
        tracing::warn!("playlist {}: could not end the reply: {err}", list.id);
    }
    tell_privately(&PoiseReplies(ctx), notes).await;
    if stop {
        return Ok(());
    }
    if let Some(cut) = cut {
        let message = CrackedMessage::ListingCapped {
            kept: cut.kept,
            total: cut.total,
        };
        courier::reply_as(ctx, message, true).await?;
    }
    if idle {
        let serenity_ctx = ctx.serenity_context();
        crate::messaging::status::show_now_playing_after(
            &ctx.data(),
            serenity_ctx.http.clone(),
            serenity_ctx.cache.clone(),
            guild,
            None,
        )
        .await;
    }
    Ok(())
}

/// Delete a playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn delete(
    ctx: Context<'_>,
    #[description = "Playlist to delete"]
    #[autocomplete = "autocomplete_list"]
    name: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    match Playlist::delete(&pool, user_of(ctx), &name).await? {
        Some(list) => say(ctx, playlist_deleted(&list.name)).await,
        None => say(ctx, playlist_unknown(&name)).await,
    }
}

/// Save a Spotify playlist, album or track into a playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn loadspotify(
    ctx: Context<'_>,
    #[description = "Spotify link to a public playlist, album or track"] link: String,
    #[description = "Playlist to save into; a new name makes one"]
    #[autocomplete = "autocomplete_list"]
    name: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let name = ListName::parse(&name)?;
    let Request::Spotify(url) = classify(link.trim(), None) else {
        return say(ctx, PLAYLIST_NOT_SPOTIFY.to_owned()).await;
    };
    let found = spotify_query(&url, ctx.data().bot_settings.get_playlist_limit()).await?;
    let mut gathered = Gathered::listing(&found.query, &url);
    gathered.cut = found.cap.map(Cut::from);
    gathered.shortfall = found.shortfall;
    save(ctx, &pool, &name, gathered).await
}

/// Which song of a list the words stand for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// Its place, 0 the first.
    One(usize),
    /// This many different songs fit.
    Many(usize),
    None,
}

/// A number is a place as `get` shows it, else an exact title. Anything else is
/// an exact title, or words from the title or artist, in any order.
fn pick(songs: &[SavedSong], wanted: &str) -> Pick {
    let wanted = one_spaced(wanted);
    let number = wanted.parse::<usize>().ok();
    if let Some(at) = number.and_then(|n| n.checked_sub(1)) {
        if at < songs.len() {
            return Pick::One(at);
        }
    }
    // A number or a few marks are inside too many titles to remove a song by.
    let by_words = number.is_none() && wanted.chars().any(char::is_alphanumeric);
    let mut fits: Vec<usize> = (0..songs.len())
        .filter(|&at| is_called(&songs[at].metadata(), &wanted))
        .collect();
    if fits.is_empty() && by_words {
        fits = (0..songs.len())
            .filter(|&at| has_words(&songs[at].metadata(), &wanted))
            .collect();
    }
    match fits.as_slice() {
        [] => Pick::None,
        [first, rest @ ..] if rest.iter().all(|&at| songs[at] == songs[*first]) => {
            Pick::One(*first)
        },
        several => Pick::Many(several.len()),
    }
}

/// Every word of `wanted`, already lowercase, is somewhere in the artist or the
/// title as it is shown.
fn has_words(meta: &AuxMetadata, wanted: &str) -> bool {
    let artist = meta.artist.as_deref().unwrap_or_default();
    let text = format!("{artist} {}", title_of(meta)).to_lowercase();
    wanted.split_whitespace().all(|word| text.contains(word))
}

/// Lowercase, with one space between words.
fn one_spaced(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// `wanted` is the whole title. A Spotify song is shown as `Artist - Track`, so
/// its track name counts too.
fn is_called(meta: &AuxMetadata, wanted: &str) -> bool {
    [Some(title_of(meta)), meta.track.as_deref()]
        .into_iter()
        .flatten()
        .any(|title| one_spaced(title) == wanted)
}

/// The songs offered to `remove`, as (label, value).
fn suggestions(songs: &[SavedSong], partial: &str) -> Vec<(String, String)> {
    let partial = one_spaced(partial);
    (1..)
        .zip(songs)
        .filter_map(|(n, song)| {
            let meta = song.metadata();
            let label = format!("{n}. {}", title_of(&meta));
            // The label too, so that a typed number offers its song.
            let fits = label.to_lowercase().contains(&partial) || has_words(&meta, &partial);
            fits.then(|| (clip(&label, CHOICE_CHARS_MAX), n.to_string()))
        })
        .take(CHOICES_MAX)
        .collect()
}

/// What was left out of a listing longer than `playlist_limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    Of {
        kept: usize,
        total: usize,
    },
    /// The source does not say how many there were.
    First(usize),
}

impl From<ListingCap> for Cut {
    fn from(cap: ListingCap) -> Self {
        Self::Of {
            kept: cap.kept,
            total: cap.total,
        }
    }
}

/// The songs a command is about to save, and what to say besides.
#[derive(Debug, Default)]
struct Gathered {
    songs: Vec<SavedSong>,
    /// Songs left out because they have no lasting link.
    linkless: usize,
    cut: Option<Cut>,
    shortfall: Option<ListingShortfall>,
}

impl Gathered {
    fn add(&mut self, song: Option<SavedSong>) {
        match song {
            Some(song) => self.songs.push(song),
            None => self.linkless += 1,
        }
    }

    /// The songs of a resolved query that needs no lookup.
    fn listing(query: &QueryType, typed: &str) -> Self {
        let songs = songs_of(query, typed);
        let linkless = usize::from(matches!(query, QueryType::NewYoutubeDl(_)) && songs.is_empty());
        Self {
            songs,
            linkless,
            ..Self::default()
        }
    }

    /// The song that's playing.
    fn playing(ctx: Context<'_>) -> Result<Self, CrackedError> {
        // An entry still loading is not playing, and has no link yet.
        let meta = ctx
            .data()
            .queue(guild_of(ctx)?)
            .current()
            .filter(|entry| !entry.pending)
            .and_then(|entry| entry.meta)
            .ok_or(CrackedError::NothingPlaying)?;
        let mut gathered = Self::default();
        gathered.add(SavedSong::from_playing(&meta));
        Ok(gathered)
    }
}

/// The songs a search or link stands for, read as `/play` reads it.
async fn look_up(ctx: Context<'_>, text: &str) -> Result<Gathered, Error> {
    let limit = ctx.data().bot_settings.get_playlist_limit();
    let resolved = resolve(classify(text, None), Limits { playlist: limit }).await?;
    let query = resolved.query.0;
    let mut gathered = match &query {
        QueryType::Keywords(_) | QueryType::VideoLink(_) => {
            let mut gathered = Gathered::default();
            gathered.add(find_song(ctx, query.clone()).await?);
            gathered
        },
        QueryType::PlaylistLink(url) => {
            // One more than the limit, to know whether anything is left out.
            let tracks = timed_expand(
                ExpandSource::YoutubePlaylist,
                ctx.data()
                    .ct_client
                    .resolve_playlist_limit(url, limit.saturating_add(1)),
            )
            .await?;
            youtube_songs(tracks, limit)
        },
        _ => Gathered::listing(&query, text),
    };
    gathered.cut = gathered.cut.or(resolved.cap.map(Cut::from));
    gathered.shortfall = resolved.shortfall;
    Ok(gathered)
}

/// Look one song up through the bot-wide resolver, holding no queue place.
async fn find_song(ctx: Context<'_>, query: QueryType) -> Result<Option<SavedSong>, CrackedError> {
    let job = Job {
        guild: guild_of(ctx)?,
        owner: Requester::User(ctx.author().id),
        kind: Kind::Single,
        block: None,
        place: None,
        label: label_of(&query),
    };
    let lookup = Lookup {
        query,
        starts_now: false,
    };
    let found = match ctx.data().music_data().resolver.run(job, lookup).await {
        Ok(found) => found,
        Err(RunError::Cancelled) => {
            return Err(CrackedError::Other("The lookup was cancelled"));
        },
        Err(RunError::Lookup(e)) => return Err(e.into()),
    };
    let link = match &found.source.link {
        PlayLink::Url(url) | PlayLink::Direct(url) | PlayLink::Lavalink(url) => Some(url.as_str()),
        PlayLink::Search(_) => None,
    };
    Ok(song_found(found.metadata, link))
}

/// Save what was gathered into `name` and say what happened.
async fn save(
    ctx: Context<'_>,
    pool: &PgPool,
    name: &ListName,
    gathered: Gathered,
) -> Result<(), Error> {
    let Gathered {
        songs,
        linkless,
        cut,
        shortfall,
    } = gathered;
    let Some(first) = songs.first() else {
        let why = if linkless > 0 {
            PLAYLIST_NO_LASTING_LINK
        } else {
            PLAYLIST_NOTHING_FOUND
        };
        return say(ctx, why.to_owned()).await;
    };
    if linkless > 0 {
        tracing::warn!("playlist: {linkless} song(s) with no lasting link skipped");
    }
    let (list, added) = Playlist::add(pool, &saver(ctx)?, name, &songs).await?;
    let title = first.metadata();
    say(ctx, added_reply(added, title_of(&title), &list.name)).await?;
    for note in notes(linkless, cut) {
        say(ctx, note).await?;
    }
    if let Some(short) = shortfall {
        let message = CrackedMessage::SpotifyListingShort {
            seen: short.seen,
            declared: short.declared,
            missing: short.missing,
        };
        courier::reply_as(ctx, message, true).await?;
    }
    Ok(())
}

/// The caller's lists that hold what has been typed. No choices without a
/// database, or on an error.
async fn autocomplete_list<'a>(
    ctx: poise::ApplicationContext<'_, Data, Error>,
    partial: &'a str,
) -> CreateAutocompleteResponse<'a> {
    let mut names = Vec::new();
    if let Some(pool) = ctx.data().database_pool.as_ref() {
        match Playlist::summaries(pool, ctx.interaction.user().id.get() as i64).await {
            Ok(lists) => names = matching(lists.into_iter().map(|list| list.name), partial),
            Err(err) => tracing::warn!("playlist autocomplete: {err}"),
        }
    }
    let choices: Vec<AutocompleteChoice<'a>> = names
        .into_iter()
        .map(|name| AutocompleteChoice::new(name.clone(), name))
        .collect();
    CreateAutocompleteResponse::new().set_choices(choices)
}

/// The songs of the list named in the same command. No choices before a list
/// is named, or on an error.
async fn autocomplete_song<'a>(
    ctx: poise::ApplicationContext<'_, Data, Error>,
    partial: &'a str,
) -> CreateAutocompleteResponse<'a> {
    let name = ctx
        .args
        .iter()
        .find_map(|option| match (option.name, &option.value) {
            ("name", ResolvedValue::String(name)) => Some(*name),
            _ => None,
        });
    let mut offered = Vec::new();
    if let (Some(name), Some(pool)) = (name, ctx.data().database_pool.as_ref()) {
        match Playlist::songs(pool, ctx.interaction.user().id.get() as i64, name).await {
            Ok(Some((_, songs))) => offered = suggestions(&songs, partial),
            Ok(None) => {},
            Err(err) => tracing::warn!("playlist song autocomplete: {err}"),
        }
    }
    let choices: Vec<AutocompleteChoice<'a>> = offered
        .into_iter()
        .map(|(label, value)| AutocompleteChoice::new(label, value))
        .collect();
    CreateAutocompleteResponse::new().set_choices(choices)
}

/// The names that hold `partial`, ignoring case, as Discord will take them.
fn matching(names: impl IntoIterator<Item = String>, partial: &str) -> Vec<String> {
    let partial = partial.to_lowercase();
    names
        .into_iter()
        .filter(|name| (1..=CHOICE_CHARS_MAX).contains(&name.chars().count()))
        .filter(|name| name.to_lowercase().contains(&partial))
        .take(CHOICES_MAX)
        .collect()
}

fn list_line(list: &PlaylistSummary) -> String {
    let name = escape(&cap(&list.name, CHOICE_CHARS_MAX));
    let noun = if list.songs == 1 { "song" } else { "songs" };
    format!("**{name}** · {} {noun}", list.songs)
}

/// The title, else the track's name, else "(untitled)". Blank counts as none.
pub(crate) fn title_of(meta: &AuxMetadata) -> &str {
    [&meta.title, &meta.track]
        .into_iter()
        .filter_map(|text| text.as_deref())
        .find(|text| !text.trim().is_empty())
        .unwrap_or(TRACK_UNTITLED)
}

/// `title` is said only when one song was added to or already there.
fn added_reply(added: Added, title: &str, name: &str) -> String {
    let Added {
        created,
        added,
        already,
    } = added;
    match (added, already) {
        (1, 0) if created => playlist_made_and_added(name, title),
        (1, 0) => playlist_added(title, name),
        (0, 1) => playlist_already(title, name),
        _ if created => playlist_loaded(added, name),
        (0, _) => playlist_all_there(already, name),
        _ => playlist_added_many(added, already, name),
    }
}

fn cut_reply(cut: Cut) -> String {
    match cut {
        Cut::Of { kept, total } => playlist_load_cut(kept, total),
        Cut::First(kept) => playlist_first_saved(kept),
    }
}

/// The songs of a YouTube listing, asked for one over the limit so that a cut
/// shows.
fn youtube_songs(mut tracks: Vec<ResolvedTrack<'_>>, limit: u64) -> Gathered {
    let cut = ListingCap::apply(&mut tracks, limit).map(|cap| Cut::First(cap.kept));
    let mut gathered = Gathered {
        cut,
        ..Gathered::default()
    };
    for track in tracks {
        // A playlist entry's query is its link.
        let link = match &track.query {
            QueryType::VideoLink(link) => link.clone(),
            _ => track.get_url(),
        };
        gathered.add(song_found(track.metadata, Some(&link)));
    }
    gathered
}

/// What is said after the result: the songs left out, then a cut.
fn notes(linkless: usize, cut: Option<Cut>) -> Vec<String> {
    let left_out = (linkless > 0).then(|| playlist_left_out(linkless));
    left_out.into_iter().chain(cut.map(cut_reply)).collect()
}

/// A song from a lookup's metadata, with the found link when the metadata has
/// none. `None`: it has no link that lasts.
fn song_found(meta: Option<AuxMetadata>, link: Option<&str>) -> Option<SavedSong> {
    let mut meta = meta.unwrap_or_default();
    if meta.source_url.is_none() {
        meta.source_url = link.map(str::to_owned);
    }
    SavedSong::from_playing(&meta)
}

/// The lines of `get`, numbered from 1.
fn song_lines(songs: &[SavedSong]) -> String {
    let lines: Vec<String> = (1..)
        .zip(songs)
        .map(|(n, song)| song_line(n, song))
        .collect();
    lines.join("\n")
}

pub(crate) fn song_line(n: usize, song: &SavedSong) -> String {
    format!("`{n}.` {}", song_text(song))
}

/// A song's title, linked where it can be, and its length.
pub(crate) fn song_text(song: &SavedSong) -> String {
    let label = TrackLabel::from_metadata(&song.metadata());
    let title = label.title_text(INLINE_TITLE_MAX);
    let title = match http_url(label.url.as_deref()) {
        Some(url) => format!("[{title}]({})", link_target(&url)),
        None => title,
    };
    let length = duration_text(label.duration)
        .map(|length| format!(" `{length}`"))
        .unwrap_or_default();
    format!("{title}{length}")
}

/// The songs of a query that needs no lookup. `typed` is what was asked for.
fn songs_of(query: &QueryType, typed: &str) -> Vec<SavedSong> {
    match query {
        QueryType::Song(song) => vec![SavedSong::from_hint(song)],
        QueryType::Songs(songs) => songs.iter().map(SavedSong::from_hint).collect(),
        QueryType::NewYoutubeDl((_, meta)) => song_found(Some(meta.clone()), Some(typed))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// Defers privately, then hands out the database: every reply after this,
/// an error included, is the caller's alone.
async fn open(ctx: Context<'_>) -> Result<PgPool, Error> {
    ctx.defer_ephemeral().await?;
    Ok(ctx.get_db_pool()?)
}

fn guild_of(ctx: Context<'_>) -> Result<GuildId, CrackedError> {
    ctx.guild_id().ok_or(CrackedError::NoGuildId)
}

fn user_of(ctx: Context<'_>) -> i64 {
    ctx.author().id.get() as i64
}

fn saver(ctx: Context<'_>) -> Result<Saver, CrackedError> {
    Ok(Saver {
        user: user_of(ctx),
        username: ctx.author().name.to_string(),
        guild: guild_of(ctx)?.get() as i64,
        channel: ctx.channel_id().get() as i64,
    })
}

async fn say(ctx: Context<'_>, text: String) -> Result<(), Error> {
    say_on(&PoiseReplies(ctx), text).await
}

/// Every `say` is the caller's alone.
async fn say_on(sink: &impl ReplySink, text: String) -> Result<(), Error> {
    let message = CrackedMessage::Other(text);
    courier::reply_on(sink, &message, &RenderCx::now(), true).await?;
    Ok(())
}

async fn page(ctx: Context<'_>, title: String, lines: String) -> Result<(), Error> {
    let style = PagedStyle {
        ephemeral: true,
        fenced: false,
    };
    let author = ctx.author().name.clone();
    create_paged_embed(ctx, author, title, lines, PAGE_SIZE, style).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
