//! `/myqueue`: a member's own queues, and what `/play` with nothing asked for
//! does with them. Every reply of `/myqueue` is the caller's alone, so the
//! commands are slash-only: a text command cannot be answered privately.

use crate::commands::playlist::{song_line, song_text, title_of};
use crate::commands::{cmd_check_music, resume_internal, voice_or_join_author};
use crate::errors::CrackedError;
use crate::guild::operations::GuildSettingsOperations;
use crate::messaging::courier::{self, PoiseReplies, ReplySink};
use crate::messaging::message::CrackedMessage;
use crate::messaging::messages::{
    brought_here, myqueue_cleared, myqueue_header, myqueue_made_named, myqueue_more,
    myqueue_other_saved, myqueue_removed, myqueue_renamed, myqueue_saved_songs, myqueue_switched,
    queue_made_room, uploads_stayed, MYQUEUE_ALREADY_CURRENT, MYQUEUE_ALREADY_SAVED,
    MYQUEUE_BAD_NAME, MYQUEUE_COPY_PLAYS, MYQUEUE_ELSEWHERE, MYQUEUE_FINISHING_ELSEWHERE,
    MYQUEUE_FINISHING_HERE, MYQUEUE_HERE, MYQUEUE_MADE, MYQUEUE_NONE, MYQUEUE_NOTHING_TO_SAVE,
    MYQUEUE_NO_SUCH_SONG, MYQUEUE_PLAYING_MARK, MYQUEUE_SAVED, MYQUEUE_SAVE_FIRST, MYQUEUE_TITLE,
    NOTHING_BROUGHT, PLAY_NOTHING_SAVED, PLAY_QUEUE_EMPTY, QUEUE_PLAYING_HERE, SHELF_NO_SUCH_QUEUE,
};
use crate::messaging::render::RenderCx;
use crate::music::from_ctx::{ActorFromCtx, OpCxFromCtx};
use crate::music::ops::{self, OpCx};
use crate::music::queue::tell_privately;
use crate::music::queue_logged::redraw_queue;
use crate::poise_ext::{ContextExt as _, PoiseContextExt as _};
use crate::utils::{create_paged_embed, PagedStyle};
use crate::{Context, Data, Error};
use crack_music::db::playlist::ListName;
use crack_music::music::audit::Actor;
use crack_music::music::door::{self, Brought};
use crack_music::music::mine::{self, Cleared, Created, NowPlaying, Removed, Saved, Switched};
use crack_music::music::play_order::PlayMode;
use crack_music::music::shelf::{Shelf, Whereabouts};
use crack_music::music::{MusicData, PlaybackOwner};
use poise::serenity_prelude::{AutocompleteChoice, CreateAutocompleteResponse, GuildId, UserId};

/// How many of a queue's songs `show` lists.
const SHOWN: usize = 10;
/// Discord's limits on autocomplete choices.
const CHOICES_MAX: usize = 25;
const PAGE_SIZE: usize = 900;

/// Your own queues, which follow you between servers.
#[poise::command(
    category = "Music",
    slash_command,
    guild_only,
    subcommand_required,
    subcommands("show", "new", "save", "here", "switch", "rename", "remove", "clear")
)]
pub async fn myqueue(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Show your queues.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn show(ctx: Context<'_>) -> Result<(), Error> {
    let data = open(ctx).await?;
    let shelf = mine::show(&data, ctx.author().id).await?;
    let playing = mine::now_playing(&data, &shelf);
    let Some(lines) = show_lines(&shelf, guild_of(ctx)?, playing.as_ref()) else {
        return say(ctx, MYQUEUE_NONE.to_owned()).await;
    };
    let style = PagedStyle {
        ephemeral: true,
        fenced: false,
    };
    let author = ctx.author().name.clone();
    create_paged_embed(
        ctx,
        author,
        MYQUEUE_TITLE.to_owned(),
        lines,
        PAGE_SIZE,
        style,
    )
    .await?;
    Ok(())
}

/// Start a new queue. The one you have now waits behind it.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn new(
    ctx: Context<'_>,
    #[description = "Name of the new queue"] name: Option<String>,
) -> Result<(), Error> {
    let data = open(ctx).await?;
    let name = name
        .filter(|name| !name.trim().is_empty())
        .map(|name| queue_name(&name))
        .transpose()?;
    let made = mine::create(&data, ctx.author().id, name.clone()).await?;
    let reply = created_reply(&made, name.as_deref(), data.rules.limit);
    say(ctx, reply).await
}

/// Save your queue, to bring it back anywhere.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn save(ctx: Context<'_>) -> Result<(), Error> {
    let data = open(ctx).await?;
    let saved = mine::save(&data, ctx.author().id, Actor::from_ctx(&ctx)).await?;
    say(ctx, saved_reply(saved, guild_of(ctx)?)).await?;
    if let Saved::Now { from, .. } = saved {
        redraw_queue(ctx, from).await;
    }
    Ok(())
}

/// Bring your queue to this server, as `/play` on its own does.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn here(ctx: Context<'_>) -> Result<(), Error> {
    bring_here(ctx, Asked::MyQueue).await
}

/// Switch to a queue that's waiting. The one in use is saved first.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn switch(
    ctx: Context<'_>,
    #[description = "Queue to switch to"]
    #[autocomplete = "autocomplete_queue"]
    queue: String,
) -> Result<(), Error> {
    let data = open(ctx).await?;
    let switched = mine::switch(&data, ctx.author().id, Actor::from_ctx(&ctx), &queue).await?;
    say(ctx, switched_reply(&switched)).await?;
    if let Switched::To {
        saved: Some((_, from)),
        ..
    } = switched
    {
        redraw_queue(ctx, from).await;
    }
    Ok(())
}

/// Name your current queue.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn rename(ctx: Context<'_>, #[description = "New name"] name: String) -> Result<(), Error> {
    let data = open(ctx).await?;
    let name = queue_name(&name)?;
    let renamed = mine::rename(&data, ctx.author().id, name.clone()).await?;
    say(ctx, renamed_reply(renamed, &name)).await
}

/// Remove one song from your queue.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn remove(
    ctx: Context<'_>,
    #[description = "Its number in /myqueue show"]
    #[min = 1]
    number: u32,
) -> Result<(), Error> {
    let data = open(ctx).await?;
    let actor = Actor::from_ctx(&ctx);
    let removed = mine::remove(&data, ctx.author().id, actor, number as usize).await?;
    say(ctx, removed_reply(&removed)).await?;
    if let Removed::Song {
        from: Some(from), ..
    } = removed
    {
        redraw_queue(ctx, from).await;
    }
    Ok(())
}

/// Delete your current queue, and any copy of it playing here.
#[poise::command(slash_command, guild_only, check = "cmd_check_music")]
async fn clear(ctx: Context<'_>) -> Result<(), Error> {
    let data = open(ctx).await?;
    let here = guild_of(ctx)?;
    let cleared = mine::clear(&data, ctx.author().id, Actor::from_ctx(&ctx), here).await?;
    say(ctx, cleared_reply(cleared)).await?;
    if let Cleared::Gone { from, copy, .. } = cleared {
        let copy = (copy && from != Some(here)).then_some(here);
        for server in from.into_iter().chain(copy) {
            redraw_queue(ctx, server).await;
        }
    }
    Ok(())
}

/// Who asked for the queue to be brought.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// `/play` with no query: seen as the server has its play replies.
    Play,
    /// `/myqueue here`: the caller's alone.
    MyQueue,
}

/// `/play` with nothing asked for, and `/myqueue here`: join the caller, bring
/// their queue, and say what came. With nothing to bring to a room that is not
/// paused, it says so without joining. A paused room resumes when songs are
/// brought to it, when the caller's queue is there, and when `/play` brings
/// nothing to it, whether there was nothing or it all stayed behind.
pub(crate) async fn bring_here(ctx: Context<'_>, asked: Asked) -> Result<(), Error> {
    let guild = guild_of(ctx)?;
    let private = asked == Asked::MyQueue
        || crate::messaging::status::reply_privately(
            ctx.data().get_ephemeral_replies(guild).await,
            ctx.is_prefix(),
        );
    // Before the join, which defers for everyone to see.
    if private {
        ctx.defer_ephemeral().await?;
    } else {
        ctx.defer().await?;
    }
    let data = ctx.data().music_data();
    if !data.slots.available() {
        return Err(CrackedError::NoDatabasePool.into());
    }
    let user = ctx.author().id;
    // A paused room is one the bot is in: there is no join to spare it.
    if !ctx.is_paused().await.unwrap_or_default() {
        if let Some(nothing) = door::nothing_to_bring(&data, user, guild).await? {
            if let BringSay::Say { text, .. } = bring_say(nothing, false, asked) {
                courier::reply_as(ctx, CrackedMessage::Other(text), private).await?;
            }
            return Ok(());
        }
    }
    voice_or_join_author(ctx).await?;

    let from = door::active_elsewhere(&data, user, guild);
    let was_idle = ctx.data().queue(guild).is_empty();
    let mode = crate::music::effective_play_mode(&ctx.data(), guild).await;
    let actor = Actor::from_ctx(&ctx);
    let brought = bring_in_mode(&data, user, guild, actor, mode).await?;
    let paused = ctx.is_paused().await.unwrap_or_default();

    let (text, note, resume) = match bring_say(brought, paused, asked) {
        BringSay::Resume if asked == Asked::Play => return resume_internal(ctx).await,
        BringSay::Resume => return resume_privately(ctx).await,
        BringSay::Say { text, note, resume } => (text, note, resume),
    };
    if resume {
        resume_quietly(ctx).await;
    }
    let reply = courier::reply_as(ctx, CrackedMessage::Other(text), private).await?;
    tell_privately(&PoiseReplies(ctx), note.into_iter().collect()).await;

    if !matches!(brought, Brought::Songs { .. }) {
        return Ok(());
    }
    ctx.data().autoplay_buffer.clear(guild);
    if crate::messaging::status::play_started_song(was_idle, ctx.data().queue(guild).len()) {
        let after = if private {
            None
        } else {
            courier::locate(ctx, &reply).await
        };
        let serenity_ctx = ctx.serenity_context();
        crate::messaging::status::show_now_playing_after(
            &ctx.data(),
            serenity_ctx.http.clone(),
            serenity_ctx.cache.clone(),
            guild,
            after,
        )
        .await;
    }
    for server in from.into_iter().chain([guild]) {
        redraw_queue(ctx, server).await;
    }
    Ok(())
}

/// `/resume` with no reply of its own: the songs brought are told of.
async fn resume_quietly(ctx: Context<'_>) {
    let resumed = async {
        let cx = OpCx::from_ctx(&ctx)?;
        let done = ops::resume(&cx).await.map_err(CrackedError::from)?;
        done.settle_now(&cx).await;
        Ok::<_, CrackedError>(())
    };
    if let Err(error) = resumed.await {
        tracing::warn!(%error, "songs were brought to a room that stays paused");
    }
}

/// `/resume`, answered to the caller alone.
async fn resume_privately(ctx: Context<'_>) -> Result<(), Error> {
    let cx = OpCx::from_ctx(&ctx)?;
    let done = ops::resume(&cx).await.map_err(CrackedError::from)?;
    courier::reply_as(ctx, done.outcome().message(), true).await?;
    done.settle_now(&cx).await;
    Ok(())
}

/// [`door::bring`], the server's queue playing in `mode` from here. 🪤 The
/// door's lease is `MusicData`'s, which knows no settings.
async fn bring_in_mode(
    data: &MusicData,
    user: UserId,
    guild: GuildId,
    actor: Actor,
    mode: PlayMode,
) -> Result<Brought, CrackedError> {
    let guard = data
        .lock_queue(guild, PlaybackOwner::Free, actor.clone())
        .await?;
    ops::set_mode(&guard, mode);
    drop(guard);
    door::bring(data, user, guild, actor).await
}

/// What answers a `/play` with nothing asked for.
#[derive(Debug, PartialEq, Eq)]
enum BringSay {
    /// As `/resume`.
    Resume,
    /// `note` is for the caller alone. `resume`: the room is paused and songs
    /// came, so it plays again.
    Say {
        text: String,
        note: Option<String>,
        resume: bool,
    },
}

fn bring_say(brought: Brought, paused: bool, asked: Asked) -> BringSay {
    let (text, note) = match brought {
        Brought::AlreadyHere if paused => return BringSay::Resume,
        // `/play` alone, with no queue to bring, is still "play".
        Brought::Nothing | Brought::EmptyInFront if paused && asked == Asked::Play => {
            return BringSay::Resume
        },
        Brought::AlreadyHere => (QUEUE_PLAYING_HERE.to_owned(), None),
        Brought::Nothing => (PLAY_NOTHING_SAVED.to_owned(), None),
        Brought::EmptyInFront => (PLAY_QUEUE_EMPTY.to_owned(), None),
        Brought::Songs { count: 0, stayed } => {
            (NOTHING_BROUGHT.to_owned(), Some(uploads_stayed(stayed)))
        },
        Brought::Songs { count, stayed } => (
            brought_here(count),
            (stayed > 0).then(|| uploads_stayed(stayed)),
        ),
    };
    let came = match brought {
        Brought::Songs { count, .. } => count > 0 || asked == Asked::Play,
        _ => false,
    };
    BringSay::Say {
        text,
        note,
        resume: paused && came,
    }
}

/// The queues of `shelf` as seen from `here`; `None`: there is none. `playing`
/// is the song of the first one that is playing: it has no number.
fn show_lines(shelf: &Shelf, here: GuildId, playing: Option<&NowPlaying>) -> Option<String> {
    let queues: Vec<String> = shelf
        .queues()
        .enumerate()
        .map(|(at, queue)| {
            let playing = playing.filter(|_| at == 0);
            let (place, songs) = match &queue.at {
                Whereabouts::Active { guild, last } if *guild == here => (MYQUEUE_HERE, last),
                Whereabouts::Active { last, .. } => (MYQUEUE_ELSEWHERE, last),
                Whereabouts::Parked { songs, .. } => (MYQUEUE_SAVED, songs),
            };
            // Where the queue is active, the playing song is the first of
            // its songs, if a move would take it; else it is beside them.
            let among = matches!(queue.at, Whereabouts::Active { .. })
                && playing.is_some_and(|now| {
                    now.listed && songs.first().is_some_and(|s| s.same_song(&now.song))
                });
            let songs = songs.get(usize::from(among)..).unwrap_or_default();
            let count = songs.len() + usize::from(playing.is_some());
            let mut lines = vec![myqueue_header(queue.name.as_deref(), place, count)];
            lines.extend(
                playing.map(|now| format!("{MYQUEUE_PLAYING_MARK} {}", song_text(&now.song))),
            );
            lines.extend((1..=SHOWN).zip(songs).map(|(n, song)| song_line(n, song)));
            if songs.len() > SHOWN {
                lines.push(myqueue_more(songs.len() - SHOWN));
            }
            lines.join("\n")
        })
        .collect();
    (!queues.is_empty()).then(|| queues.join("\n\n"))
}

fn created_reply(made: &Created, name: Option<&str>, kept: usize) -> String {
    let Created::Made { dropped } = made else {
        return MYQUEUE_SAVE_FIRST.to_owned();
    };
    let mut reply = name.map_or_else(|| MYQUEUE_MADE.to_owned(), myqueue_made_named);
    if let Some(songs) = dropped.as_ref().map(|queue| queue.len()).filter(|&n| n > 0) {
        reply = format!("{reply}\n{}", queue_made_room(songs, kept));
    }
    reply
}

/// `reply`, saying too that a copy of the songs plays on.
fn with_copy(reply: String, copied: bool) -> String {
    if copied {
        format!("{reply}\n{MYQUEUE_COPY_PLAYS}")
    } else {
        reply
    }
}

/// `reply`, saying too how many uploads stayed where the queue was.
fn with_stayed(reply: String, stayed: usize) -> String {
    match stayed {
        0 => reply,
        _ => format!("{reply}\n{}", uploads_stayed(stayed)),
    }
}

fn saved_reply(saved: Saved, here: GuildId) -> String {
    match saved {
        Saved::Finishing { there } if there == here => MYQUEUE_FINISHING_HERE.to_owned(),
        Saved::Finishing { .. } => MYQUEUE_FINISHING_ELSEWHERE.to_owned(),
        Saved::Now { moved, .. } if moved.songs == 0 => {
            with_stayed(MYQUEUE_NOTHING_TO_SAVE.to_owned(), moved.stayed)
        },
        Saved::Now { moved, .. } => {
            let reply = with_copy(myqueue_saved_songs(moved.songs), moved.copied);
            with_stayed(reply, moved.stayed)
        },
        Saved::Already => MYQUEUE_ALREADY_SAVED.to_owned(),
        Saved::NoQueue => MYQUEUE_NONE.to_owned(),
    }
}

fn switched_reply(switched: &Switched) -> String {
    match switched {
        Switched::Current => MYQUEUE_ALREADY_CURRENT.to_owned(),
        Switched::Unknown => SHELF_NO_SUCH_QUEUE.to_owned(),
        Switched::To { to, saved } => {
            let reply = myqueue_switched(to.name.as_deref(), to.len());
            match saved {
                Some((moved, _)) if moved.songs > 0 => {
                    let reply = format!("{reply}\n{}", myqueue_other_saved(moved.songs));
                    with_stayed(with_copy(reply, moved.copied), moved.stayed)
                },
                Some((moved, _)) => with_stayed(reply, moved.stayed),
                None => reply,
            }
        },
    }
}

fn renamed_reply(renamed: bool, name: &str) -> String {
    if renamed {
        myqueue_renamed(name)
    } else {
        MYQUEUE_NONE.to_owned()
    }
}

fn removed_reply(removed: &Removed) -> String {
    match removed {
        Removed::Song { song, .. } => myqueue_removed(title_of(&song.metadata())),
        Removed::NoSuch => MYQUEUE_NO_SUCH_SONG.to_owned(),
        Removed::NoQueue => MYQUEUE_NONE.to_owned(),
    }
}

fn cleared_reply(cleared: Cleared) -> String {
    match cleared {
        Cleared::Gone { songs, .. } => myqueue_cleared(songs),
        Cleared::NoQueue => MYQUEUE_NONE.to_owned(),
    }
}

/// The queues behind the slot's that hold what has been typed, as
/// (label, value).
fn queue_choices(shelf: &Shelf, partial: &str) -> Vec<(String, String)> {
    let partial = partial.to_lowercase();
    shelf
        .queues()
        .skip(1)
        .map(|queue| (mine::choice_label(queue), queue.id.to_string()))
        .filter(|(label, _)| label.to_lowercase().contains(&partial))
        .take(CHOICES_MAX)
        .collect()
}

/// The caller's waiting queues. No choices without a database, or on an
/// error.
async fn autocomplete_queue<'a>(
    ctx: poise::ApplicationContext<'_, Data, Error>,
    partial: &'a str,
) -> CreateAutocompleteResponse<'a> {
    let data = ctx.data().music_data();
    let user = ctx.interaction.user().id;
    let shelf = match data.slots.peek(user) {
        Some(shelf) => Some(shelf),
        None => mine::show(&data, user).await.ok(),
    };
    let choices: Vec<AutocompleteChoice<'a>> = shelf
        .map(|shelf| queue_choices(&shelf, partial))
        .unwrap_or_default()
        .into_iter()
        .map(|(label, id)| AutocompleteChoice::new(label, id))
        .collect();
    CreateAutocompleteResponse::new().set_choices(choices)
}

fn queue_name(raw: &str) -> Result<String, CrackedError> {
    ListName::parse(raw)
        .map(|name| name.as_str().to_owned())
        .map_err(|_| CrackedError::Other(MYQUEUE_BAD_NAME))
}

/// Defers privately, then hands out the player: every reply after this, an
/// error included, is the caller's alone.
async fn open(ctx: Context<'_>) -> Result<MusicData, Error> {
    ctx.defer_ephemeral().await?;
    let data = ctx.data().music_data();
    if !data.slots.available() {
        return Err(CrackedError::NoDatabasePool.into());
    }
    Ok(data)
}

fn guild_of(ctx: Context<'_>) -> Result<GuildId, CrackedError> {
    ctx.guild_id().ok_or(CrackedError::NoGuildId)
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

#[cfg(test)]
mod tests;
