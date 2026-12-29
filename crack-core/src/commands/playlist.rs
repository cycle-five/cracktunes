//! `/playlist`: a member's own saved lists of songs. Every reply is the
//! caller's alone, so the commands are slash-only: a text command cannot be
//! answered privately.

use crate::commands::{cmd_check_music, voice_or_join_author};
use crate::config::note_command_failed;
use crate::db::playlist::{Added, ListName, Playlist, PlaylistSummary, SavedSong, Saver};
use crate::errors::CrackedError;
use crate::messaging::courier::{self, PoiseReplies};
use crate::messaging::format::{
    cap, duration_text, escape, http_url, link_target, TrackLabel, INLINE_TITLE_MAX,
};
use crate::messaging::message::CrackedMessage;
use crate::messaging::messages::{
    playlist_added, playlist_already, playlist_created, playlist_deleted, playlist_load_cut,
    playlist_loaded, playlist_made_and_added, playlist_no_songs, playlist_taken, playlist_unknown,
    PLAYLISTS, PLAYLIST_NONE, PLAYLIST_NOT_SPOTIFY, PLAYLIST_NO_LASTING_LINK, TRACK_UNTITLED,
};
use crate::music::query::{spotify_query, ListingCap};
use crate::music::queue::{queue_keyword_list, say_list_end, PlayTrace};
use crate::poise_ext::ContextExt as _;
use crate::utils::{create_paged_embed, PagedStyle};
use crate::{Context, Data, Error};
use crack_music::intake::{classify, Request};
use crack_music::music::guild_queue::Place;
use crack_types::QueryType;
use poise::serenity_prelude::{AutocompleteChoice, CreateAutocompleteResponse, GuildId};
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
    subcommands("addto", "create", "delete", "get", "list", "loadspotify", "play")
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
    match Playlist::create(&pool, &by, &name, &[]).await? {
        Some(list) => say(ctx, playlist_created(&list.name)).await,
        None => say(ctx, playlist_taken(name.as_str())).await,
    }
}

/// Add the song that's playing to a playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn addto(
    ctx: Context<'_>,
    #[description = "Playlist to add to; a new name makes one"]
    #[autocomplete = "autocomplete_list"]
    name: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let name = ListName::parse(&name)?;
    let guild = guild_of(ctx)?;
    // An entry still loading is not playing, and has no link yet.
    let meta = ctx
        .data()
        .queue(guild)
        .current()
        .filter(|entry| !entry.pending)
        .and_then(|entry| entry.meta)
        .ok_or(CrackedError::NothingPlaying)?;
    let Some(song) = SavedSong::from_playing(&meta) else {
        return say(ctx, PLAYLIST_NO_LASTING_LINK.to_owned()).await;
    };
    let (list, added) = Playlist::add(&pool, &saver(ctx)?, &name, &song).await?;
    say(ctx, added_reply(added, title_of(&meta), &list.name)).await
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
    // The songs are queued by now: a lost edit must not fail the command.
    if let Err(err) = say_list_end(&PoiseReplies(ctx), &reply, trace.list.as_ref(), failed).await {
        tracing::warn!("playlist {}: could not end the reply: {err}", list.id);
    }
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

/// Save a Spotify playlist, album or track as a new playlist.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn loadspotify(
    ctx: Context<'_>,
    #[description = "Spotify link to a public playlist, album or track"] link: String,
    #[description = "Name of the new playlist"] name: String,
) -> Result<(), Error> {
    let pool = open(ctx).await?;
    let name = ListName::parse(&name)?;
    let by = saver(ctx)?;
    // Asked before Spotify is, which takes seconds.
    if Playlist::find(&pool, by.user, name.as_str())
        .await?
        .is_some()
    {
        return say(ctx, playlist_taken(name.as_str())).await;
    }
    let Request::Spotify(url) = classify(link.trim(), None) else {
        return say(ctx, PLAYLIST_NOT_SPOTIFY.to_owned()).await;
    };
    let found = spotify_query(&url, ctx.data().bot_settings.get_playlist_limit()).await?;
    let songs = songs_of(found.query);
    let Some(list) = Playlist::create(&pool, &by, &name, &songs).await? else {
        return say(ctx, playlist_taken(name.as_str())).await;
    };
    say(ctx, playlist_loaded(songs.len(), &list.name)).await?;
    if let Some(cut) = found.cap {
        say(ctx, playlist_load_cut(cut.kept, cut.total)).await?;
    }
    if let Some(short) = found.shortfall {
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
        match Playlist::summaries(pool, ctx.interaction.user.id.get() as i64).await {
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
fn title_of(meta: &AuxMetadata) -> &str {
    [&meta.title, &meta.track]
        .into_iter()
        .filter_map(|text| text.as_deref())
        .find(|text| !text.trim().is_empty())
        .unwrap_or(TRACK_UNTITLED)
}

fn added_reply(added: Added, title: &str, name: &str) -> String {
    match added {
        Added::Created => playlist_made_and_added(name, title),
        Added::Added => playlist_added(title, name),
        Added::Already => playlist_already(title, name),
    }
}

/// The lines of `get`, numbered from 1.
fn song_lines(songs: &[SavedSong]) -> String {
    let lines: Vec<String> = (1..)
        .zip(songs)
        .map(|(n, song)| song_line(n, song))
        .collect();
    lines.join("\n")
}

fn song_line(n: usize, song: &SavedSong) -> String {
    let label = TrackLabel::from_metadata(&song.metadata());
    let title = label.title_text(INLINE_TITLE_MAX);
    let title = match http_url(label.url.as_deref()) {
        Some(url) => format!("[{title}]({})", link_target(&url)),
        None => title,
    };
    let length = duration_text(label.duration)
        .map(|length| format!(" `{length}`"))
        .unwrap_or_default();
    format!("`{n}.` {title}{length}")
}

/// The songs to save from what a Spotify link resolved to.
fn songs_of(query: QueryType) -> Vec<SavedSong> {
    match query {
        QueryType::Song(song) => vec![SavedSong::from_hint(&song)],
        QueryType::Songs(songs) => songs.iter().map(SavedSong::from_hint).collect(),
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
    courier::reply_as(ctx, CrackedMessage::Other(text), true).await?;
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
mod tests {
    use super::{
        added_reply, list_line, matching, playlist, song_line, song_lines, songs_of, title_of,
    };
    use crate::db::playlist::{Added, PlaylistSummary, SavedSong};
    use crate::messaging::messages::{
        playlist_added, playlist_already, playlist_created, playlist_deleted, playlist_load_cut,
        playlist_loaded, playlist_made_and_added, playlist_no_songs, playlist_taken,
        playlist_unknown,
    };
    use crack_types::{Hint, QueryType};
    use songbird::input::AuxMetadata;
    use std::time::Duration;

    fn hint(title: &str, id: Option<&str>) -> Hint {
        Hint {
            title: title.to_owned(),
            artists: Vec::new(),
            album: None,
            duration: None,
            cover: None,
            spotify_id: id.map(str::to_owned),
        }
    }

    #[test]
    fn it_registers_every_subcommand() {
        let command = playlist();
        assert!(command.subcommand_required);
        let mut names: Vec<&str> = command
            .subcommands
            .iter()
            .map(|c| c.name.as_ref())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "addto",
                "create",
                "delete",
                "get",
                "list",
                "loadspotify",
                "play"
            ]
        );
        for sub in &command.subcommands {
            assert!(sub.slash_action.is_some(), "{}", sub.name);
            assert!(sub.guild_only && !sub.checks.is_empty(), "{}", sub.name);
            let completes = sub
                .parameters
                .iter()
                .any(|p| p.name == "name" && p.autocomplete_callback.is_some());
            assert_eq!(
                completes,
                ["addto", "delete", "get", "play"].contains(&sub.name.as_ref()),
                "{}",
                sub.name
            );
        }
    }

    /// A text command cannot be answered privately, and the lists are private.
    #[test]
    fn no_playlist_command_can_be_typed_as_text() {
        let command = playlist();
        for command in std::iter::once(&command).chain(&command.subcommands) {
            assert!(command.prefix_action.is_none(), "{}", command.name);
            assert!(command
                .subcommands
                .iter()
                .all(|c| c.prefix_action.is_none()));
        }
    }

    #[test]
    fn each_way_of_adding_has_its_own_reply() {
        assert_eq!(
            added_reply(Added::Created, "Song", "mix"),
            "📃 Made **mix** and added **Song**."
        );
        assert_eq!(
            added_reply(Added::Added, "Song", "mix"),
            "📃 Added **Song** to **mix**."
        );
        assert_eq!(
            added_reply(Added::Already, "Song", "mix"),
            "**Song** is already in **mix**."
        );
    }

    #[test]
    fn a_blank_title_falls_back_to_the_track_then_untitled() {
        let meta = |title: Option<&str>, track: Option<&str>| AuxMetadata {
            title: title.map(str::to_owned),
            track: track.map(str::to_owned),
            ..AuxMetadata::default()
        };
        assert_eq!(title_of(&meta(Some("Title"), Some("Track"))), "Title");
        assert_eq!(title_of(&meta(Some("  "), Some("Track"))), "Track");
        assert_eq!(title_of(&meta(None, Some(""))), "(untitled)");
    }

    #[test]
    fn long_names_and_titles_are_cut() {
        let name = "n".repeat(101);
        let summary = PlaylistSummary {
            name: name.clone(),
            songs: 1,
        };
        assert_eq!(
            list_line(&summary),
            format!("**{}…** · 1 song", "n".repeat(100))
        );
        let long = SavedSong::from_hint(&hint(&"t".repeat(61), None));
        assert_eq!(song_line(1, &long), format!("`1.` {}…", "t".repeat(60)));
        assert_eq!(
            playlist_unknown(&name),
            format!(
                "You don't have a playlist called **{}…**. `/playlist list` shows yours.",
                "n".repeat(100)
            )
        );
    }

    #[test]
    fn songs_are_numbered_from_one() {
        let songs = [
            SavedSong::from_hint(&hint("First", None)),
            SavedSong::from_hint(&hint("Second", None)),
        ];
        assert_eq!(song_lines(&songs), "`1.` First\n`2.` Second");
    }

    #[test]
    fn only_lists_that_match_are_offered() {
        let names = |all: &[&str]| all.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            matching(names(&["Road Trip", "gym", "ROADS"]), "road"),
            ["Road Trip", "ROADS"]
        );
        let many: Vec<String> = (0..30).map(|i| format!("list {i}")).collect();
        assert_eq!(matching(many, "").len(), 25);
        // Discord refuses a choice that is empty or over 100 characters.
        let long = "é".repeat(101);
        let fits = "é".repeat(100);
        assert_eq!(
            matching(names(&[&long, "", &fits]), ""),
            std::slice::from_ref(&fits)
        );
    }

    #[test]
    fn song_lines_escape_titles() {
        let song = SavedSong::from_playing(&AuxMetadata {
            title: Some("a*b @everyone [x](y)".into()),
            source_url: Some("https://example.com/a_(1)".into()),
            duration: Some(Duration::from_secs(187)),
            ..AuxMetadata::default()
        })
        .expect("a lasting link");
        assert_eq!(
            song_line(1, &song),
            "`1.` [a\\*b \\@everyone \\[x\\](y)](https://example.com/a_%281%29) `3:07`"
        );
    }

    #[test]
    fn a_song_line_without_link_or_length() {
        let song = SavedSong::from_hint(&hint("Song", None));
        assert_eq!(song_line(2, &song), "`2.` Song");
    }

    #[test]
    fn one_song_and_many_songs() {
        let summary = |songs| PlaylistSummary {
            name: "a*b".into(),
            songs,
        };
        assert_eq!(list_line(&summary(1)), "**a\\*b** · 1 song");
        assert_eq!(list_line(&summary(12)), "**a\\*b** · 12 songs");
        assert_eq!(list_line(&summary(0)), "**a\\*b** · 0 songs");
        assert_eq!(
            playlist_loaded(1, "mix"),
            "📃 Saved 1 song as **mix**. `/playlist play` queues it."
        );
        assert_eq!(
            playlist_loaded(3, "mix"),
            "📃 Saved 3 songs as **mix**. `/playlist play` queues them."
        );
        assert_eq!(
            playlist_load_cut(300, 412),
            "⚠️ **300 of 412** songs saved: that's the most I take from one playlist at a time."
        );
    }

    #[test]
    fn replies_escape_names_and_titles() {
        let (name, title) = ("@n", "*t*");
        let (n, t) = ("**\\@n**", "**\\*t\\***");
        assert_eq!(
            playlist_created(name),
            format!("📃 Made {n}. Play a song and use `/playlist addto` to put it in.")
        );
        assert_eq!(
            playlist_taken(name),
            format!("You already have a playlist called {n}.")
        );
        assert_eq!(playlist_added(title, name), format!("📃 Added {t} to {n}."));
        assert_eq!(
            playlist_made_and_added(name, title),
            format!("📃 Made {n} and added {t}.")
        );
        assert_eq!(
            playlist_already(title, name),
            format!("{t} is already in {n}.")
        );
        assert_eq!(
            playlist_unknown(name),
            format!("You don't have a playlist called {n}. `/playlist list` shows yours.")
        );
        assert_eq!(
            playlist_no_songs(name),
            format!("{n} has no songs yet. Play one and use `/playlist addto`.")
        );
        assert_eq!(playlist_deleted(name), format!("🗑️ Deleted {n}."));
        assert!(playlist_loaded(2, name).contains(n));
    }

    #[test]
    fn a_spotify_answer_becomes_songs() {
        let one = hint("One", Some("abc"));
        let two = hint("Two", None);
        assert_eq!(
            songs_of(QueryType::Song(one.clone())),
            [SavedSong::from_hint(&one)]
        );
        assert_eq!(
            songs_of(QueryType::Songs(vec![one.clone(), two.clone()])),
            [SavedSong::from_hint(&one), SavedSong::from_hint(&two)]
        );
        assert!(songs_of(QueryType::None).is_empty());
    }
}
