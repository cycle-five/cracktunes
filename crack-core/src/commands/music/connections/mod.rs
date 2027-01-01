//! `/connections`: build the queue together, each song connecting to the one
//! before it.
//!
//! 🔑 The game never owns playback, unlike the voice games: it only adds songs
//! to the back of the ordinary queue, so `/play`, `/skip` and the rest keep
//! working around it. It lives in memory and ends when the bot leaves voice.

mod state;

pub(crate) use self::state::{Chain, CONNECTIONS_PREFIX};
use self::state::{Passed, Position, Press as GamePress, Song, CONNECTION_MAX, IDEAS};
use crate::{
    commands::{
        cmd_check_music,
        music::{doplay::autocomplete, gp::gp_voice_players},
        permissions::music_access,
        voice_or_join_author,
    },
    errors::CrackedError,
    messaging::{
        courier,
        format::{clip, TrackLabel},
        message::CrackedMessage,
        queue_panel,
        render::{render, RenderCx, Rendered},
        status,
        transport::{DiscordModalPress, DiscordPress, DiscordTransport, Press},
    },
    music::{
        audit::Actor,
        effective_play_mode,
        from_ctx::ActorFromCtx,
        queue::{build_track, enqueue_track_back},
        queue_logged::Notes,
    },
    Context, Data, Error,
};
use crack_music::intake::{classify, resolve_one};
use crack_music::music::{door, ops, view::QueueEntry};
use crack_testing::{query_from_label, ResolvedTrack};
use rand::seq::IndexedRandom;
use serenity::all::{
    Cache, ChannelId, ComponentInteraction, Context as SerenityContext, CreateInputText,
    CreateLabel, CreateModal, CreateModalComponent, GenericChannelId, GuildId, InputTextStyle,
    LabelComponent, Member, ModalComponent, ModalInteraction, User, UserId,
};
use std::{sync::Arc, time::Duration};

/// The modal's fields.
const SONG_FIELD: &str = "song";
const CONNECTION_FIELD: &str = "connection";
/// Discord's limits on a modal's title and a field's description.
const MODAL_TITLE_MAX: usize = 45;
const MODAL_DESC_MAX: usize = 100;
/// The command the buttons and the modal stand for, for the music check.
const ADD_COMMAND: &str = "connections add";

/// How long a turn lasts unless `/connections start` says otherwise.
const TURN_SECS: u16 = 120;
/// How much longer a turn may last while its song is being looked up.
const LOOKUP_GRACE_SECS: u64 = 60;

const NO_GAME: &str = "There’s no Connections game running. Start one with `/connections start`.";
const GAME_ENDED: &str =
    "That Connections game has ended. Start a new one with `/connections start`.";

/// Build the queue together: each song connects to the one before it.
#[poise::command(
    category = "Games",
    slash_command,
    guild_only,
    subcommands(
        "connections_start",
        "connections_add",
        "connections_show",
        "connections_optout",
        "connections_optin",
        "connections_kick",
        "connections_end"
    ),
    subcommand_required
)]
pub(crate) async fn connections(_: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Start a game of Connections. It picks up from the last song in the queue, if there is one.
#[poise::command(slash_command, guild_only, rename = "start", check = "cmd_check_music")]
async fn connections_start(
    ctx: Context<'_>,
    #[description = "Seconds each person gets before they are skipped (default 120)"]
    #[min = 30]
    #[max = 600]
    turn_time: Option<u16>,
) -> Result<(), Error> {
    let guild = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    ctx.defer_ephemeral().await?;
    if data.connections_games.contains_key(&guild) {
        return Err(
            "A Connections game is already running. See it with `/connections show`.".into(),
        );
    }
    let voice = voice_or_join_author(ctx).await?.channel().await;
    require_same_voice(voice, voice_of(ctx.cache(), guild, ctx.author().id))?;

    let opener = data.queue(guild).entries().last().and_then(queued_song);
    // Whoever starts it goes first.
    let host = ctx.author().id;
    let mut players = vec![host];
    players.extend(
        listeners(ctx.cache(), guild, voice)
            .into_iter()
            .filter(|user| *user != host),
    );
    let chain = Chain::new(
        ctx.id(),
        ctx.channel_id(),
        opener,
        players,
        turn_time.unwrap_or(TURN_SECS),
        now(),
    );
    let (card, rows) = chain.start_card(idea());
    let out = chain.with_turn(card, rows);
    match data.connections_games.entry(guild) {
        dashmap::Entry::Occupied(_) => {
            return Err(
                "A Connections game is already running. See it with `/connections show`.".into(),
            );
        },
        dashmap::Entry::Vacant(slot) => {
            slot.insert(chain);
        },
    }
    let transport = DiscordTransport::of(ctx.serenity_context());
    start_timer(&data, ctx.serenity_context(), guild);
    let text = match courier::post_message(&transport, ctx.channel_id(), &out).await {
        Ok(_) => "Connections started.",
        Err(error) => {
            tracing::warn!(%guild, "posting a Connections game's start failed: {error}");
            "Connections started, but I can’t post in this channel. Add songs with `/connections add`."
        },
    };
    courier::reply_rendered(ctx, Rendered::text(text), true).await?;
    Ok(())
}

/// Queue a song that connects to the last one.
#[poise::command(slash_command, guild_only, rename = "add", check = "cmd_check_music")]
async fn connections_add(
    ctx: Context<'_>,
    #[description = "Song link or search query"]
    #[autocomplete = "autocomplete"]
    song: String,
    #[description = "How it connects to the last song, in any way you like"]
    #[max_length = 200]
    connection: Option<String>,
) -> Result<(), Error> {
    let guild = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // Read before the lookup: the player is answering the song they can see.
    let at = ctx
        .data()
        .connections_games
        .get(&guild)
        .map(|chain| chain.position())
        .ok_or(NO_GAME)?;
    ctx.defer_ephemeral().await?;
    let adder = Adder {
        guild,
        user: ctx.author().id,
        channel: ctx.channel_id(),
        actor: Actor::from_ctx(&ctx),
    };
    // Discord can submit a suggestion's label in place of its link.
    let song = query_from_label(&song);
    let answer = add_song(
        &ctx.data(),
        ctx.serenity_context(),
        adder,
        at,
        &song,
        connection.as_deref(),
    )
    .await
    .unwrap_or_else(Refusal::rendered);
    courier::reply_rendered(ctx, answer, true).await?;
    Ok(())
}

/// See the songs connected so far. Only you see the answer.
#[poise::command(slash_command, guild_only, rename = "show", check = "cmd_check_music")]
async fn connections_show(ctx: Context<'_>) -> Result<(), Error> {
    let guild = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let out = match ctx.data().connections_games.get(&guild) {
        Some(chain) => {
            let (card, rows) = chain.show_card();
            Rendered::card(card).with_rows(rows)
        },
        None => Rendered::text(NO_GAME),
    };
    courier::reply_rendered(ctx, out, true).await?;
    Ok(())
}

/// Sit out the game's turns. You can still vote, and rejoin with /connections optin.
#[poise::command(
    slash_command,
    guild_only,
    rename = "optout",
    check = "cmd_check_music"
)]
async fn connections_optout(ctx: Context<'_>) -> Result<(), Error> {
    let user = ctx.author().id;
    change_players(
        ctx,
        "You’re out of the turns. Use `/connections optin` to rejoin.",
        &format!("<@{user}> is sitting out."),
        |chain, listeners| chain.opt_out(user, listeners, now()),
    )
    .await
}

/// Rejoin the game's turns after opting out.
#[poise::command(slash_command, guild_only, rename = "optin", check = "cmd_check_music")]
async fn connections_optin(ctx: Context<'_>) -> Result<(), Error> {
    let user = ctx.author().id;
    change_players(
        ctx,
        "You’re back in. Your turn will come round.",
        &format!("<@{user}> is back in."),
        |chain, listeners| chain.opt_in(user, listeners, now()),
    )
    .await
}

/// Remove someone from this Connections game (needs Manage Server).
#[poise::command(
    slash_command,
    guild_only,
    rename = "kick",
    required_permissions = "MANAGE_GUILD",
    check = "cmd_check_music"
)]
async fn connections_kick(
    ctx: Context<'_>,
    #[description = "Who to remove. They can't rejoin until the next game"] user: User,
) -> Result<(), Error> {
    let user = user.id;
    change_players(
        ctx,
        &format!("Removed <@{user}> from this game. Their songs stay."),
        &format!("<@{user}> was removed from the game."),
        |chain, listeners| chain.kick(user, listeners, now()),
    )
    .await
}

/// Apply `change` to the running chain and answer privately with `done`, or
/// with why not. If the turn moved, say so to everyone, starting with `why`.
async fn change_players(
    ctx: Context<'_>,
    done: &str,
    why: &str,
    change: impl FnOnce(&mut Chain, &[UserId]) -> Result<bool, &'static str>,
) -> Result<(), Error> {
    let guild = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    let voice = data.voices.of(guild).channel().await;
    let listeners = listeners(ctx.cache(), guild, voice);
    let changed = match data.connections_games.get_mut(&guild) {
        Some(mut chain) => change(&mut chain, &listeners),
        None => Err(NO_GAME),
    };
    let text = match changed {
        Ok(_) => done,
        Err(refusal) => refusal,
    };
    let answered = courier::reply_rendered(ctx, Rendered::text(text), true).await;
    // The turn is announced even if that answer was lost.
    if changed == Ok(true) {
        announce_turn(&data, ctx.serenity_context(), guild, why).await;
    }
    answered?;
    Ok(())
}

/// `user`'s voice state changed: pass their turn on if they left.
pub(crate) async fn pass_if_gone(data: &Data, ctx: &SerenityContext, guild: GuildId, user: UserId) {
    let is_up = |chain: &Chain| chain.up() == Some(user);
    if !data
        .connections_games
        .get(&guild)
        .is_some_and(|c| is_up(&c))
    {
        return;
    }
    let voice = data.voices.of(guild).channel().await;
    // Not connected: the bot is leaving, which ends the chain.
    if voice.is_none() || voice_of(&ctx.cache, guild, user) == voice {
        return;
    }
    let listeners = listeners(&ctx.cache, guild, voice);
    let passed = match data.connections_games.get_mut(&guild) {
        Some(mut chain) if is_up(&chain) => {
            chain.advance(&listeners, Passed::Out, now());
            true
        },
        _ => false,
    };
    if passed {
        announce_turn(data, ctx, guild, &format!("<@{user}> left.")).await;
    }
}

/// Post whose turn it is now, where the chain was started, and time it.
async fn announce_turn(data: &Data, ctx: &SerenityContext, guild: GuildId, why: &str) {
    start_timer(data, ctx, guild);
    let message = data
        .connections_games
        .get(&guild)
        .map(|chain| (chain.text(), chain.turn_message(why, idea())));
    if let Some((channel, out)) = message {
        courier::post_to_channel(&DiscordTransport::of(ctx), channel, out).await;
    }
}

/// Time the turn the chain is on, and each one after it that runs out. The
/// task ends at the first turn that ends another way: whatever ended it
/// started a timer of its own.
fn start_timer(data: &Data, ctx: &SerenityContext, guild: GuildId) {
    let Some(mut timed) = data
        .connections_games
        .get(&guild)
        .and_then(|c| Timed::of(&c))
    else {
        return;
    };
    let data = data.clone();
    let transport = DiscordTransport::of(ctx);
    tokio::spawn(async move {
        loop {
            timed.wait(&data, guild).await;
            let voice = data.voices.of(guild).channel().await;
            let listeners = listeners(&transport.cache, guild, voice);
            let Some(expired) = timed.expire(&data, guild, &listeners) else {
                return;
            };
            courier::post_to_channel(&transport, expired.channel, expired.message).await;
            match expired.next {
                Some(next) => timed = next,
                None => return,
            }
        }
    });
}

/// One turn, as its timer knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Timed {
    chain: u64,
    turn: u64,
    secs: u16,
}

/// What a turn running out leaves to do.
struct Expired {
    channel: GenericChannelId,
    message: Rendered,
    /// The turn to time next, unless anyone may go.
    next: Option<Timed>,
}

impl Timed {
    /// The turn `chain` is on; `None` if anyone may go, which is not timed.
    fn of(chain: &Chain) -> Option<Self> {
        chain.up().map(|_| Self {
            chain: chain.id(),
            turn: chain.turn(),
            secs: chain.turn_secs(),
        })
    }

    fn is_on(self, chain: &Chain) -> bool {
        Self::of(chain) == Some(self)
    }

    /// Sleep until the turn is over: its time, and then a little more while
    /// its song is being looked up.
    async fn wait(self, data: &Data, guild: GuildId) {
        tokio::time::sleep(Duration::from_secs(self.secs.into())).await;
        for _ in 0..LOOKUP_GRACE_SECS {
            let looking_up = data
                .connections_games
                .get(&guild)
                .is_some_and(|chain| self.is_on(&chain) && chain.is_looking_up());
            if !looking_up {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Pass the turn on, if the chain is still on it.
    fn expire(self, data: &Data, guild: GuildId, listeners: &[UserId]) -> Option<Expired> {
        let mut chain = data.connections_games.get_mut(&guild)?;
        let slow = chain.up().filter(|_| self.is_on(&chain))?;
        chain.advance(listeners, Passed::Missed, now());
        Some(Expired {
            channel: chain.text(),
            message: chain.turn_message(&format!("⏭️ <@{slow}> ran out of time."), idea()),
            next: Self::of(&chain),
        })
    }
}

/// End the game and see how it went. Its songs stay in the queue.
#[poise::command(slash_command, guild_only, rename = "end", check = "cmd_check_music")]
async fn connections_end(ctx: Context<'_>) -> Result<(), Error> {
    let guild = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    // Taken out first, so the map is not held across the reply.
    let ended = ctx.data().connections_games.remove(&guild);
    let (out, private) = match ended {
        Some((_, chain)) => match chain.recap_card() {
            Some(card) => (Rendered::card(card), false),
            None => (
                Rendered::text("Connections ended. Nobody added a song."),
                false,
            ),
        },
        None => (Rendered::text(NO_GAME), true),
    };
    courier::reply_rendered(ctx, out, private).await?;
    Ok(())
}

/// The bot left voice, and the queue with it: end the chain, and sum it up
/// where it was started if anyone played.
pub(crate) async fn end_on_disconnect(data: &Data, ctx: &SerenityContext, guild: GuildId) {
    let Some((_, chain)) = data.connections_games.remove(&guild) else {
        return;
    };
    if let Some(card) = chain.recap_card() {
        let transport = DiscordTransport::of(ctx);
        courier::post_to_channel(&transport, chain.text(), Rendered::card(card)).await;
    }
}

/// Why a song was not added.
#[derive(Debug)]
enum Refusal {
    Rule(String),
    Failed(CrackedError),
}

impl From<String> for Refusal {
    fn from(text: String) -> Self {
        Self::Rule(text)
    }
}

impl From<CrackedError> for Refusal {
    fn from(error: CrackedError) -> Self {
        Self::Failed(error)
    }
}

impl Refusal {
    fn rendered(self) -> Rendered {
        match self {
            Self::Rule(text) => Rendered::text(text),
            Self::Failed(error) => render(&CrackedMessage::from(error), &RenderCx::now()),
        }
    }
}

/// Who is adding a song, and where from.
struct Adder {
    guild: GuildId,
    user: UserId,
    channel: GenericChannelId,
    actor: Actor,
}

/// Look `query` up, queue it at the back and add it to the chain, then post
/// its card. What to tell whoever added it.
async fn add_song(
    data: &Data,
    ctx: &SerenityContext,
    who: Adder,
    at: Position,
    query: &str,
    connection: Option<&str>,
) -> Result<Rendered, Refusal> {
    let Adder {
        guild,
        user,
        channel,
        ..
    } = who;
    // Refused before the lookup where it can be: that takes seconds.
    let voice = data.voices.of(guild).channel().await;
    require_same_voice(voice, voice_of(&ctx.cache, guild, user))?;
    checked(data, guild, |chain| chain.check(user, at, connection))?;
    let query = query.trim();
    if query.is_empty() {
        return Err(CrackedError::NoQuery.into());
    }
    hold_clock(data, guild, user, true);
    let resolved = look_up(data, query).await;
    if resolved.is_err() {
        hold_clock(data, guild, user, false);
    }
    let resolved = resolved?.with_user_id(user);

    let from = door::active_elsewhere(&data.music_data(), user, guild);
    let chained = chain_song(data, &who, at, connection, &resolved, |voice| {
        require_same_voice(voice, voice_of(&ctx.cache, guild, user))?;
        Ok(listeners(&ctx.cache, guild, voice))
    })
    .await;
    if chained.is_err() {
        hold_clock(data, guild, user, false);
    }
    let Chained {
        link,
        started,
        notes,
    } = chained?;
    let (number, card) = link.unzip();

    if number.is_some() {
        start_timer(data, ctx, guild);
    }
    let transport = Arc::new(DiscordTransport::of(ctx));
    let mut posted = None;
    if let Some(card) = card {
        posted = courier::post_to_channel(transport.as_ref(), channel, card).await;
    }
    if started {
        status::show_now_playing_after(data, ctx.http.clone(), ctx.cache.clone(), guild, posted)
            .await;
    }
    // The songs came from there, and its message still lists them.
    if let Some(from) = from.filter(|_| notes.brought > 0 || notes.stayed > 0) {
        queue_panel::redraw(data, transport.clone(), from).await;
    }
    queue_panel::redraw(data, transport, guild).await;

    let text = match (number, posted) {
        (Some(number), Some(_)) => format!("Added as #{number} in Connections."),
        (Some(number), None) => {
            format!("Added as #{number} in Connections, but I can’t post its card in this channel.")
        },
        (None, _) => "Your song is queued, but the game ended while I looked it up.".to_owned(),
    };
    let mut lines = vec![text];
    lines.extend(notes.lines(data.rules.limit));
    Ok(Rendered::text(lines.join("\n")))
}

/// What [`chain_song`] did.
#[derive(Debug)]
struct Chained {
    /// The song's number and its card; `None` if the game ended meanwhile.
    link: Option<(usize, Rendered)>,
    /// Nothing played here before, and something does now.
    started: bool,
    /// What it did to the person's queues.
    notes: Notes,
}

/// Queue `resolved` at the back as `who`'s own song, as `/play` does, and add
/// it to the chain. `listening` is who hears the bot's channel, or why `who`
/// may not add there.
async fn chain_song(
    data: &Data,
    who: &Adder,
    at: Position,
    connection: Option<&str>,
    resolved: &ResolvedTrack<'static>,
    listening: impl Fn(Option<ChannelId>) -> Result<Vec<UserId>, CrackedError>,
) -> Result<Chained, Refusal> {
    let Adder { guild, user, .. } = *who;
    let music = data.music_data();
    let mode = effective_play_mode(data, guild).await;
    let idle = data.queue(guild).is_empty();
    let track = build_track(resolved, &data.http_client)?;
    let song = resolved_song(resolved);
    let mut refused = None;
    // 🔑 Every add holds the lease from its last check to its push, so two
    // songs cannot both connect to the same one.
    let entered = door::adding(
        &music,
        user,
        guild,
        who.actor.clone(),
        async |guard, turn| {
            // 🪤 The door's lease knows no settings.
            ops::set_mode(guard, mode);
            let listeners = listening(guard.voice().channel().await)?;
            let allowed = checked(data, guild, |chain| {
                chain.check(user, at, connection)?;
                chain.check_new(&song)
            });
            if let Err(text) = allowed {
                refused = Some(text);
                return Err(CrackedError::Other("the chain refused the song"));
            }
            let was_empty = guard.queue().is_empty();
            enqueue_track_back(guard, turn, track).await;
            // `/connections end` does not take the lease, so the chain may be gone.
            let link = data
                .connections_games
                .get_mut(&guild)
                .filter(|chain| chain.id() == at.chain)
                .and_then(|mut chain| {
                    let number = chain.push(song, user, connection, idea());
                    chain.advance(&listeners, Passed::Added(user), now());
                    let (card, rows) = chain.link_card(number)?;
                    Some((number, chain.with_turn(card, rows)))
                });
            Ok((link, was_empty))
        },
    )
    .await;
    let entered = entered.map_err(|error| refused.map_or(Refusal::Failed(error), Refusal::Rule))?;
    let mut notes = Notes::of(&entered);
    notes.queued(&music, user).await;
    let (link, was_empty) = entered.value;
    Ok(Chained {
        link,
        // A song that was brought may be what started.
        started: was_empty || (idle && notes.brought > 0),
        notes,
    })
}

/// The one song `query` stands for.
async fn look_up(data: &Data, query: &str) -> Result<ResolvedTrack<'static>, CrackedError> {
    let query = resolve_one(classify(query, None)).await?;
    data.ct_client
        .resolve_track(query)
        .await
        .map_err(CrackedError::TrackFail)
}

/// Stop or restart the clock on `user`'s turn around a lookup.
fn hold_clock(data: &Data, guild: GuildId, user: UserId, looking_up: bool) {
    if let Some(mut chain) = data.connections_games.get_mut(&guild) {
        chain.hold(user, looking_up);
    }
}

/// Run `check` on the guild's chain, if it has one.
fn checked(
    data: &Data,
    guild: GuildId,
    check: impl FnOnce(&Chain) -> Result<(), String>,
) -> Result<(), String> {
    match data.connections_games.get(&guild) {
        Some(chain) => check(&chain),
        None => Err(GAME_ENDED.to_owned()),
    }
}

/// The voice channel `user` is in.
fn voice_of(cache: &Cache, guild: GuildId, user: UserId) -> Option<ChannelId> {
    cache.guild(guild)?.voice_states.get(&user)?.channel_id
}

/// A chain is for the people listening: `user` must be where the bot is.
fn require_same_voice(bot: Option<ChannelId>, user: Option<ChannelId>) -> Result<(), CrackedError> {
    let bot = bot.ok_or(CrackedError::NotConnected)?;
    if user == Some(bot) {
        Ok(())
    } else {
        Err(CrackedError::WrongVoiceChannel)
    }
}

/// The people in the bot's voice channel.
fn listeners(cache: &Cache, guild: GuildId, voice: Option<ChannelId>) -> Vec<UserId> {
    voice.map_or_else(Vec::new, |voice| gp_voice_players(cache, guild, voice))
}

/// Unix seconds.
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn idea() -> &'static str {
    IDEAS.choose(&mut rand::rng()).copied().unwrap_or(IDEAS[0])
}

/// A queued entry as a song to start from; `None` while it is still loading.
fn queued_song(entry: &QueueEntry) -> Option<Song> {
    let meta = entry.meta.as_ref().filter(|_| !entry.pending)?;
    Some(Song {
        label: TrackLabel::from_metadata(meta),
        thumbnail: meta.thumbnail.clone(),
    })
}

fn resolved_song(track: &ResolvedTrack<'_>) -> Song {
    let meta = track.metadata.as_ref();
    Song {
        label: TrackLabel {
            title: Some(track.get_title()),
            url: Some(track.get_url()),
            duration: meta.and_then(|m| m.duration),
        },
        thumbnail: meta.and_then(|m| m.thumbnail.clone()),
    }
}

/// The modal behind "Add a song", naming the song to connect to.
fn add_modal(chain: &Chain) -> CreateModal<'static> {
    let song = CreateInputText::new(InputTextStyle::Short, SONG_FIELD)
        .placeholder("Song link or search")
        .max_length(300)
        .required(true);
    let song = CreateModalComponent::Label(CreateLabel::input_text("Song", song));
    let at = chain.position();
    let Some(last) = chain.last_song() else {
        return CreateModal::new(at.modal_id(), "Open Connections").components(vec![song]);
    };
    // Plain text here: a modal does not render markdown.
    let title = last.label.title.as_deref().unwrap_or("the last song");
    let connection = CreateInputText::new(InputTextStyle::Paragraph, CONNECTION_FIELD)
        .placeholder(format!("Maybe {}", idea()))
        .max_length(CONNECTION_MAX)
        .required(true);
    CreateModal::new(
        at.modal_id(),
        clip(&format!("After: {title}"), MODAL_TITLE_MAX),
    )
    .components(vec![
        song,
        CreateModalComponent::Label(
            CreateLabel::input_text("How does it connect?", connection)
                .description(clip(&format!("To {title}, in any way"), MODAL_DESC_MAX)),
        ),
    ])
}

/// What was typed into the modal's `field`.
fn typed(components: &[ModalComponent], field: &str) -> Option<String> {
    components.iter().find_map(|component| match component {
        ModalComponent::Label(label) => match &label.component {
            LabelComponent::InputText(input) if &*input.custom_id == field => {
                Some(input.value.to_string())
            },
            _ => None,
        },
        _ => None,
    })
}

/// Who pressed a chain's button.
struct Presser<'a> {
    guild: Option<GuildId>,
    user: UserId,
    is_bot: bool,
    member: Option<&'a Member>,
    channel: GenericChannelId,
    voice: Option<ChannelId>,
}

pub(crate) async fn handle_button(
    data: &Data,
    ctx: &SerenityContext,
    button: &ComponentInteraction,
) -> Result<(), Error> {
    let press = DiscordPress {
        http: &ctx.http,
        interaction: button,
    };
    let who = Presser {
        guild: button.guild_id,
        user: button.user.id,
        is_bot: button.user.bot(),
        member: button.member.as_deref(),
        channel: button.channel_id,
        voice: button
            .guild_id
            .and_then(|guild| voice_of(&ctx.cache, guild, button.user.id)),
    };
    let bot_voice = match button.guild_id {
        Some(guild) => data.voices.of(guild).channel().await,
        None => None,
    };
    answer_button(data, &press, &button.data.custom_id, who, bot_voice).await
}

/// [`handle_button`] without Discord.
async fn answer_button(
    data: &Data,
    press: &dyn Press,
    custom_id: &str,
    who: Presser<'_>,
    bot_voice: Option<ChannelId>,
) -> Result<(), Error> {
    let answer = match press_answer(data, custom_id, who, bot_voice).await {
        Ok(answer) => answer,
        Err(refusal) => return Ok(press.respond(refusal.rendered(), true).await?),
    };
    match answer {
        Answer::Modal(modal) => press.open_modal(*modal).await?,
        Answer::Redraw(card) => press.update(card).await?,
    }
    Ok(())
}

enum Answer {
    Modal(Box<CreateModal<'static>>),
    Redraw(Rendered),
}

async fn press_answer(
    data: &Data,
    custom_id: &str,
    who: Presser<'_>,
    bot_voice: Option<ChannelId>,
) -> Result<Answer, Refusal> {
    let ended = || Refusal::Rule(GAME_ENDED.to_owned());
    let guild = who.guild.ok_or_else(ended)?;
    let (id, pressed) = GamePress::parse(custom_id).ok_or_else(ended)?;
    music_access(
        data,
        guild,
        who.member,
        who.is_bot,
        who.channel,
        ADD_COMMAND,
    )
    .await?;
    // Asked before the voice check: an old card outlives the bot's visit.
    let mut chain = data
        .connections_games
        .get_mut(&guild)
        .filter(|chain| chain.id() == id)
        .ok_or_else(ended)?;
    require_same_voice(bot_voice, who.voice)?;
    match pressed {
        // Any card's button adds to the end of the chain as it is now.
        GamePress::Add => {
            chain.check_turn(who.user)?;
            Ok(Answer::Modal(Box::new(add_modal(&chain))))
        },
        GamePress::Vote(number, vote) => {
            chain
                .vote(number, who.user, vote)
                .map_err(|text| Refusal::Rule(text.to_owned()))?;
            let (card, rows) = chain.link_card(number).ok_or_else(ended)?;
            Ok(Answer::Redraw(Rendered::card(card).with_rows(rows)))
        },
    }
}

pub(crate) async fn handle_modal(
    data: &Data,
    ctx: &SerenityContext,
    modal: &ModalInteraction,
) -> Result<(), Error> {
    let press = DiscordModalPress {
        http: &ctx.http,
        interaction: modal,
    };
    // Deferred first: looking the song up takes longer than Discord waits.
    courier::acknowledge(&press).await;
    let answer = submitted(data, ctx, modal)
        .await
        .unwrap_or_else(Refusal::rendered);
    press.followup(answer, true).await?;
    Ok(())
}

async fn submitted(
    data: &Data,
    ctx: &SerenityContext,
    modal: &ModalInteraction,
) -> Result<Rendered, Refusal> {
    let ended = || Refusal::Rule(GAME_ENDED.to_owned());
    let guild = modal.guild_id.ok_or_else(ended)?;
    let at = Position::parse(&modal.data.custom_id).ok_or_else(ended)?;
    music_access(
        data,
        guild,
        modal.member.as_deref(),
        modal.user.bot(),
        modal.channel_id,
        ADD_COMMAND,
    )
    .await?;
    let song = typed(&modal.data.components, SONG_FIELD).unwrap_or_default();
    let connection = typed(&modal.data.components, CONNECTION_FIELD);
    let adder = Adder {
        guild,
        user: modal.user.id,
        channel: modal.channel_id,
        actor: Actor::button(modal.user.id, ADD_COMMAND),
    };
    add_song(data, ctx, adder, at, &song, connection.as_deref()).await
}

#[cfg(test)]
mod tests;
