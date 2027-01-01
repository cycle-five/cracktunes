use super::playback::{gp_after_close, gp_open_round, gp_voice_players, GpPlayback};
use super::{lobby, statistic};
pub(in crate::commands::music::gp) use crate::commands::music_utils::defer_if_slow;
use crate::music::from_ctx::ActorFromCtx;
use crate::{
    commands::cmd_check_music,
    commands::music::gp_prompts::{draw_prompts, draw_wrong_prompts, GpCategory, WrongPromptTheme},
    commands::voice_or_join_author,
    errors::CrackedError,
    http_utils::SendMessageParams,
    messaging::message::CrackedMessage,
    messaging::messages::GP_SCOREBOARD,
    messaging::{courier, transport::DiscordTransport},
    music::queue::{force_skip_top_track, stop_queue, stop_queue_saved},
    music::PlaybackOwner,
    poise_ext::PoiseContextExt,
    Context, CrackedResult, Error,
};
use ::serenity::all::{
    AutocompleteChoice, ChannelId, CreateAutocompleteResponse, GuildId, ResolvedValue, UserId,
};
use crack_gp::gp::{
    gp_rendered, now, user_refs, GpCard, GpJoinOutcome, GpLobby, GpPhase, GpReveal,
    GpVoteFullOutcome, GpVoteSkipOutcome, LobbyMode, GP_DEFAULT_CLIPS, GP_DEFAULT_CLIP_LENGTH_SECS,
    GP_DEFAULT_CLIP_START_SECS, GP_MAX_CLIP_LENGTH_SECS, GP_MAX_CLIP_START_SECS, GP_MAX_ROUNDS,
    GP_MAX_TIMER_SECS, GP_MIN_CLIP_LENGTH_SECS, GP_MIN_TIMER_SECS, GP_PARK_GRACE_SECS,
    STAT_NOT_ALLOWED,
};
use crack_music::{
    intake::{classify, resolve_one},
    music::{
        audit::Actor,
        door::{self, Saved},
        policy::{Emptied, Playing},
        view::{QueueEntry, Standing},
        MusicData,
    },
};
use poise::ChoiceParameter;
use std::{borrow::Cow, sync::Arc, time::Duration};

// ------------------------------------------------------------------
// Commands
// ------------------------------------------------------------------

async fn author_display_name(ctx: Context<'_>) -> String {
    match ctx.author_member().await {
        Some(m) => m.display_name().to_string(),
        None => ctx.author().name.to_string(),
    }
}

fn gp_vc_members(ctx: Context<'_>, vc: ChannelId) -> Vec<UserId> {
    ctx.guild_id().map_or_else(Vec::new, |guild_id| {
        gp_voice_players(&ctx.serenity_context().cache, guild_id, vc)
    })
}

/// The game is for the people in the room: acting on a running game means being in
/// its voice channel. `/gp submit` needs only this much -- submitting is how you
/// join -- while everything else also goes through [`gp_require_player`].
fn gp_require_in_game_vc(ctx: Context<'_>, guild_id: GuildId) -> CrackedResult<ChannelId> {
    if ctx.data().gp_stat_games.contains_key(&guild_id) {
        return Err(CrackedError::Other(
            "📊 Guess the Statistic has no songs. Pick who it is from the dropdown, or use `/aa status`, `/aa close` or `/aa end`.",
        ));
    }
    let game_vc = ctx
        .data()
        .gp_voice_channel(guild_id)
        .ok_or(CrackedError::NoGameInProgress)?;
    if ctx.author_vc() != Some(game_vc) {
        return Err(CrackedError::NotInGameVoiceChannel);
    }
    Ok(game_vc)
}

/// In the voice channel *and* actually playing. `/gp end` is the deliberate
/// exception to both, so an admin can always kill a game from outside it.
fn gp_require_player(ctx: Context<'_>, guild_id: GuildId) -> CrackedResult<ChannelId> {
    let game_vc = gp_require_in_game_vc(ctx, guild_id)?;
    ctx.data().gp_require_player(guild_id, ctx.author().id)?;
    Ok(game_vc)
}

fn gp_playback(ctx: Context<'_>, guild_id: GuildId) -> GpPlayback {
    GpPlayback {
        data: ctx.data().clone(),
        transport: Arc::new(DiscordTransport::of(ctx.serenity_context())),
        cache: Some(ctx.serenity_context().cache.clone()),
        guild_id,
    }
}

/// Aux Anonymous: get a prompt, secretly submit a song, guess whose is whose.
#[poise::command(
    rename = "aa",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    aliases("guiltypleasure"),
    subcommands(
        "gp_start",
        "gp_join",
        "gp_submit",
        "gp_close",
        "gp_skip",
        "gp_voteskip",
        "gp_votefull",
        "gp_status",
        "gp_end",
        "gp_saved",
        "gp_statistic",
        "gp_help"
    )
)]
pub async fn gp(ctx: Context<'_>) -> Result<(), Error> {
    courier::reply_as(ctx, GpCard::Rules.into(), false).await?;
    Ok(())
}

/// Aux Anonymous by its full name. Works the same as /aa.
#[poise::command(
    rename = "auxanonymous",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    hide_in_help,
    subcommands(
        "gp_start",
        "gp_join",
        "gp_submit",
        "gp_close",
        "gp_skip",
        "gp_voteskip",
        "gp_votefull",
        "gp_status",
        "gp_end",
        "gp_saved",
        "gp_statistic",
        "gp_help"
    )
)]
pub async fn gp_full_name(ctx: Context<'_>) -> Result<(), Error> {
    courier::reply_as(ctx, GpCard::Rules.into(), false).await?;
    Ok(())
}

/// The old name of /aa, Aux Anonymous. Both work the same.
#[poise::command(
    rename = "gp",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    hide_in_help,
    subcommands(
        "gp_start",
        "gp_join",
        "gp_submit",
        "gp_close",
        "gp_skip",
        "gp_voteskip",
        "gp_votefull",
        "gp_status",
        "gp_end",
        "gp_saved",
        "gp_statistic",
        "gp_help"
    )
)]
pub async fn gp_old_name(ctx: Context<'_>) -> Result<(), Error> {
    courier::reply_as(ctx, GpCard::Rules.into(), false).await?;
    Ok(())
}

/// Classic category names and the aliases prefix commands accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, poise::ChoiceParameter)]
pub enum GpCategoryChoice {
    /// First, so it tops the dropdown; also what `/gp start` plays when no
    /// category is given. `mixed` is the name it had before.
    #[name = "🎲 Random"]
    #[name = "random"]
    #[name = "mixed"]
    Random,
    #[name = "☑️ Pick several…"]
    #[name = "pick"]
    PickSeveral,
    #[name = "🥹 Nostalgia"]
    #[name = "nostalgia"]
    Nostalgia,
    #[name = "🔥 Slightly More Dangerous"]
    #[name = "dangerous"]
    Dangerous,
    #[name = "🎶 The Really Good Game Prompts"]
    #[name = "good_game"]
    GoodGame,
    #[name = "🚗 Car / Driving"]
    #[name = "car"]
    Car,
    #[name = "🌿 Altered-State / Chill"]
    #[name = "chill"]
    Chill,
    #[name = "😭 Emotional"]
    #[name = "emotional"]
    Emotional,
    #[name = "🤢 Bad Music"]
    #[name = "bad_music"]
    BadMusic,
    #[name = "🎧 Hyper-Specific"]
    #[name = "hyper_specific"]
    HyperSpecific,
    #[name = "🖤 Weirdly Revealing"]
    #[name = "revealing"]
    Revealing,
    #[name = "😂 Game Chaos"]
    #[name = "chaos"]
    Chaos,
    #[name = "⚡ One-Worders"]
    #[name = "one_worders"]
    OneWorders,
    #[name = "🎤 Social / Go-To"]
    #[name = "social"]
    Social,
    #[name = "😈 Guilty Pleasures / Secret Taste"]
    #[name = "guilty"]
    Guilty,
    #[name = "💋 Sex / Romance / Attraction"]
    #[name = "romance"]
    Romance,
    #[name = "🥀 Emotional Damage"]
    #[name = "damage"]
    Damage,
    #[name = "🕺 Chaotic / Funny"]
    #[name = "funny"]
    Funny,
    #[name = "🧠 Personality Reveals"]
    #[name = "personality"]
    Personality,
}

impl From<GpCategoryChoice> for GpCategory {
    fn from(choice: GpCategoryChoice) -> Self {
        match choice {
            GpCategoryChoice::Random => Self::Random,
            GpCategoryChoice::PickSeveral => Self::PickSeveral,
            GpCategoryChoice::Nostalgia => Self::Nostalgia,
            GpCategoryChoice::Dangerous => Self::Dangerous,
            GpCategoryChoice::GoodGame => Self::GoodGame,
            GpCategoryChoice::Car => Self::Car,
            GpCategoryChoice::Chill => Self::Chill,
            GpCategoryChoice::Emotional => Self::Emotional,
            GpCategoryChoice::BadMusic => Self::BadMusic,
            GpCategoryChoice::HyperSpecific => Self::HyperSpecific,
            GpCategoryChoice::Revealing => Self::Revealing,
            GpCategoryChoice::Chaos => Self::Chaos,
            GpCategoryChoice::OneWorders => Self::OneWorders,
            GpCategoryChoice::Social => Self::Social,
            GpCategoryChoice::Guilty => Self::Guilty,
            GpCategoryChoice::Romance => Self::Romance,
            GpCategoryChoice::Damage => Self::Damage,
            GpCategoryChoice::Funny => Self::Funny,
            GpCategoryChoice::Personality => Self::Personality,
        }
    }
}

/// `/gp start`'s reveal dropdown. The first `#[name]` is what Discord shows;
/// the second is what a prefix command types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, poise::ChoiceParameter)]
pub enum GpRevealChoice {
    #[name = "🤐 At the end of the round"]
    #[name = "round"]
    Round,
    #[name = "🎉 After each song"]
    #[name = "song"]
    Song,
}

impl From<GpRevealChoice> for GpReveal {
    fn from(choice: GpRevealChoice) -> Self {
        match choice {
            GpRevealChoice::Round => Self::Round,
            GpRevealChoice::Song => Self::Song,
        }
    }
}

/// Choose the rules used by the game. The first name is the Discord label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, poise::ChoiceParameter)]
pub enum GpModeChoice {
    #[name = "Classic"]
    #[name = "classic"]
    Classic,
    #[name = "Wrong Prompt"]
    #[name = "wrong_prompt"]
    WrongPrompt,
    #[name = "Guess the Statistic"]
    #[name = "statistic"]
    Statistic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpCategorySelection {
    Random,
    PickSeveral,
    Classic(GpCategory),
    WrongPrompt(WrongPromptTheme),
}

impl GpCategorySelection {
    pub(super) fn from_name(value: &str) -> Option<Self> {
        let value = value.trim();
        if let Some(choice) = GpCategoryChoice::from_name(value) {
            return Some(match GpCategory::from(choice) {
                GpCategory::Random => Self::Random,
                GpCategory::PickSeveral => Self::PickSeveral,
                category => Self::Classic(category),
            });
        }
        WrongPromptTheme::ALL
            .into_iter()
            .find(|theme| {
                theme.key().eq_ignore_ascii_case(value) || theme.label().eq_ignore_ascii_case(value)
            })
            .map(Self::WrongPrompt)
    }

    /// The mode this category belongs to, when it says.
    fn mode(self) -> Option<LobbyMode> {
        match self {
            Self::Random | Self::PickSeveral => None,
            Self::Classic(_) => Some(LobbyMode::Classic),
            Self::WrongPrompt(_) => Some(LobbyMode::WrongPrompt),
        }
    }
}

/// The mode the lobby opens with: the one asked for, or the one the category
/// belongs to. `None` leaves it to the lobby's buttons.
pub(super) fn gp_lobby_mode(
    mode: Option<GpModeChoice>,
    category: Option<GpCategorySelection>,
) -> CrackedResult<Option<LobbyMode>> {
    let mode = mode.map(|mode| match mode {
        GpModeChoice::Classic => LobbyMode::Classic,
        GpModeChoice::WrongPrompt => LobbyMode::WrongPrompt,
        GpModeChoice::Statistic => LobbyMode::Statistic,
    });
    let of_category = category.and_then(GpCategorySelection::mode);
    match (mode, of_category) {
        (Some(LobbyMode::Statistic), _) if category.is_some() => Err(CrackedError::Other(
            "Guess the Statistic has no categories. Leave category empty.",
        )),
        (Some(LobbyMode::Classic), Some(LobbyMode::WrongPrompt)) => Err(CrackedError::Other(
            "Choose Wrong Prompt under mode to use that theme.",
        )),
        (Some(LobbyMode::WrongPrompt), Some(LobbyMode::Classic)) => Err(CrackedError::Other(
            "Choose a Wrong Prompt theme, Random, or Pick several under category.",
        )),
        _ => Ok(mode.or(of_category)),
    }
}

// Discord's category options come from autocomplete. Keep a typed prefix
// argument so a leading round count such as `!gp start 5` can still skip it.
#[poise::async_trait]
impl poise::SlashArgument for GpCategorySelection {
    async fn extract(
        ctx: &::serenity::all::Context,
        interaction: &::serenity::all::CommandInteraction,
        value: &ResolvedValue<'_>,
    ) -> Result<Self, poise::SlashArgError> {
        let value = <String as poise::SlashArgument>::extract(ctx, interaction, value).await?;
        Self::from_name(&value).ok_or_else(|| {
            poise::SlashArgError::new_parse(
                CrackedError::Other("Choose a category from the suggestions.").into(),
                value,
            )
        })
    }

    fn create(
        option: ::serenity::all::CreateCommandOption<'_>,
    ) -> ::serenity::all::CreateCommandOption<'_> {
        <String as poise::SlashArgument>::create(option)
    }
}

#[poise::async_trait]
impl<'a> poise::PopArgument<'a> for GpCategorySelection {
    async fn pop_from(
        args: &'a str,
        attachment_index: usize,
        ctx: &::serenity::all::Context,
        msg: &::serenity::all::Message,
    ) -> Result<(&'a str, usize, Self), (Error, Option<String>)> {
        let (args, index, value) =
            <String as poise::PopArgument<'a>>::pop_from(args, attachment_index, ctx, msg).await?;
        let category = Self::from_name(&value).ok_or_else(|| {
            (
                CrackedError::Other("Choose a valid category.").into(),
                Some(value),
            )
        })?;
        Ok((args, index, category))
    }
}

pub(super) fn gp_category_suggestions(
    mode: GpModeChoice,
    partial: &str,
) -> Vec<(&'static str, &'static str)> {
    let mut suggestions = vec![
        (GpCategory::Random.display(), "random"),
        (GpCategory::PickSeveral.display(), "pick"),
    ];
    match mode {
        GpModeChoice::Classic => suggestions.extend(
            GpCategory::CATEGORIES
                .into_iter()
                .filter_map(|category| Some((category.display(), category.key()?))),
        ),
        GpModeChoice::WrongPrompt => suggestions.extend(
            WrongPromptTheme::ALL
                .into_iter()
                .map(|theme| (theme.label(), theme.key())),
        ),
        GpModeChoice::Statistic => suggestions.clear(),
    }
    let query = partial.trim().to_lowercase();
    suggestions
        .retain(|(label, key)| label.to_lowercase().contains(&query) || key.contains(&query));
    suggestions
}

async fn gp_category_autocomplete<'a>(
    ctx: poise::ApplicationContext<'_, crate::Data, Error>,
    partial: &'a str,
) -> CreateAutocompleteResponse<'a> {
    let mode = ctx
        .args
        .iter()
        .find_map(|option| match (option.name, &option.value) {
            ("mode", ResolvedValue::Integer(index)) => {
                GpModeChoice::from_index(usize::try_from(*index).ok()?)
            },
            _ => None,
        })
        .unwrap_or(GpModeChoice::Classic);
    let choices = gp_category_suggestions(mode, partial)
        .into_iter()
        .map(|(label, value)| AutocompleteChoice::new(label, value))
        .collect();
    CreateAutocompleteResponse::new().set_choices(Cow::Owned(choices))
}

/// Set up a game in your voice channel: pick the mode, change its settings, start.
// Live-Discord glue: it needs a poise Context (a voice channel, a lobby the
// host answers). Its parts are tested; the choice conversions by
// `the_gp_choices_keep_their_names`.
#[cfg_attr(test, mutants::skip)]
#[allow(clippy::too_many_arguments)]
#[poise::command(
    rename = "start",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    check = "cmd_check_music"
)]
pub async fn gp_start(
    ctx: Context<'_>,
    // Before `category`: its autocomplete reads `mode`, and Discord only
    // passes the options already filled in, which hosts fill in order.
    #[description = "Skip the first step: Classic, Wrong Prompt or Guess the Statistic."]
    mode: Option<GpModeChoice>,
    #[description = "Choose a category or theme for your mode. Defaults to Random."]
    #[autocomplete = "gp_category_autocomplete"]
    category: Option<GpCategorySelection>,
    #[description = "Number of rounds (Classic: 5, Wrong Prompt: 3, Statistic: 5)."]
    #[min = 1]
    #[max = 20]
    rounds: Option<u32>,
    #[description = "Seconds to send a song (default 180), or to guess in Guess the Statistic (45)."]
    #[min = 30]
    #[max = 600]
    timer: Option<u32>,
    #[description = "Play a clip of each song instead of all of it (default yes)."] clips: Option<
        bool,
    >,
    #[description = "Seconds into each song the clip starts (default 30, needs clips)."]
    #[min = 0]
    #[max = 120]
    clip_start: Option<u32>,
    #[description = "Seconds of each song to play (default 45, needs clips)."]
    #[min = 20]
    #[max = 300]
    clip_length: Option<u32>,
    #[description = "Name submitters only at the end of the round (default), or after each song."]
    reveal: Option<GpRevealChoice>,
    #[description = "Sum each round up in a results embed when it ends (default yes; always on with reveal:round)."]
    results: Option<bool>,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    if data.gp_is_active(guild_id) || data.gp_stat_games.contains_key(&guild_id) {
        return Err(CrackedError::GameAlreadyRunning.into());
    }
    let vc = ctx.author_vc().ok_or(CrackedError::NotConnected)?;
    let host = ctx.author().id;
    let mode = match gp_lobby_mode(mode, category) {
        Ok(mode) => mode,
        Err(err) => {
            courier::reply_as(ctx, GpCard::Line(err.to_string()).into(), true).await?;
            return Ok(());
        },
    };
    // Asked before the lobby opens, so the host isn't refused only at Start.
    let statistic_allowed = statistic::is_allowed(&data, guild_id).await;
    if mode == Some(LobbyMode::Statistic) && !statistic_allowed {
        courier::reply_as(ctx, GpCard::Line(STAT_NOT_ALLOWED.into()).into(), true).await?;
        return Ok(());
    }
    let (mut categories, mut themes) = (Vec::new(), Vec::new());
    match category {
        Some(GpCategorySelection::Classic(category)) => categories.push(category),
        Some(GpCategorySelection::WrongPrompt(theme)) => themes.push(theme),
        Some(GpCategorySelection::Random | GpCategorySelection::PickSeveral) | None => {},
    }
    let clip_length = clip_length
        .map_or(GP_DEFAULT_CLIP_LENGTH_SECS, u64::from)
        .clamp(GP_MIN_CLIP_LENGTH_SECS, GP_MAX_CLIP_LENGTH_SECS);
    let clip_start = clip_start
        .map_or(GP_DEFAULT_CLIP_START_SECS, u64::from)
        .min(GP_MAX_CLIP_START_SECS);
    let setup = GpLobby {
        id: ctx.id(),
        host,
        voice: vc,
        message: None,
        mode,
        categories,
        themes,
        rounds: rounds.map(|n| n.clamp(1, GP_MAX_ROUNDS)),
        timer_secs: timer.map(|secs| u64::from(secs).clamp(GP_MIN_TIMER_SECS, GP_MAX_TIMER_SECS)),
        clip_start: Duration::from_secs(clip_start),
        clip_length: clips
            .unwrap_or(GP_DEFAULT_CLIPS)
            .then_some(Duration::from_secs(clip_length)),
        reveal: reveal.map(GpReveal::from).unwrap_or_default(),
        round_results: results.unwrap_or(true),
        joined: vec![host],
        statistic_allowed,
    };
    let Some(setup) = lobby::run(ctx, guild_id, setup).await? else {
        return Ok(());
    };
    // Looked up again: the lobby can be open long enough for the host to have
    // left the channel, or for someone to have started the mode that does not
    // claim playback.
    if data.gp_stat_games.contains_key(&guild_id) {
        return Err(CrackedError::GameAlreadyRunning.into());
    }
    if ctx.author_vc() != Some(vc) {
        return Err(CrackedError::NotInGameVoiceChannel.into());
    }
    if setup.mode == Some(LobbyMode::Statistic) {
        let timer = u32::try_from(setup.timer_secs()).ok();
        return statistic::start(ctx, guild_id, vc, Some(setup.rounds()), timer).await;
    }
    let host_name = author_display_name(ctx).await;

    // Join (or reuse) the call, and make sure it is the host's channel.
    voice_or_join_author(ctx).await?;
    if let Some(chan) = ctx.data().voices.of(guild_id).channel().await {
        if chan.get() != vc.get() {
            return Err(CrackedError::WrongVoiceChannel.into());
        }
    }

    let rounds = setup.rounds() as usize;
    let timer_secs = setup.timer_secs();
    let clip = setup.clip();
    let wrong_prompt = setup.mode == Some(LobbyMode::WrongPrompt);
    // Wrong Prompt always reveals at the end of the round.
    let reveal = if wrong_prompt {
        GpReveal::Round
    } else {
        setup.reveal
    };
    let round_results = setup.round_results || reveal == GpReveal::Round;
    let category = if wrong_prompt {
        format!("Wrong Prompt · {}", setup.themes().display())
    } else {
        setup.categories().display()
    };

    // Create the game first so the global TrackEndHandler ignores the End
    // event that stopping an existing queue fires.
    let opened = if wrong_prompt {
        let mut pairs = draw_wrong_prompts(&setup.themes(), &mut rand::rng());
        let rounds = rounds.min(pairs.len());
        // Game state takes each successive pair from the back of the deck.
        pairs.reverse();
        data.gp_data().gp_start_wrong_prompt(
            guild_id,
            host,
            host_name,
            vc,
            ctx.channel_id(),
            setup.joined.clone(),
            pairs,
            rounds,
            timer_secs,
            clip,
            now(),
        )?
    } else {
        let categories = setup.categories();
        let prompts = draw_prompts(&categories, rounds, &mut rand::rng());
        data.gp_start(
            guild_id,
            host,
            host_name,
            vc,
            ctx.channel_id(),
            categories,
            prompts,
            timer_secs,
            clip,
            reveal,
            round_results,
            now(),
        )?
    };
    // `data.gp_start` above claimed the lease, so the game owns playback by the
    // time we reach here and this must lock as `Game`; `Free` would be refused
    // and the previous queue would keep playing underneath the new game.
    // 🪤 Do NOT reorder the claim below this call to make the guild `Free`
    // here: creating the game first is load-bearing, for the reason the comment
    // above `data.gp_start` gives. Locking as `Game` cannot be refused (`as_`
    // matches both `Free` and `Game`), so this `?` cannot orphan the game that
    // was just created.
    // The lease is released before the Discord round trip below -- `stop_queue`
    // fires `End` inline on songbird's event task, which must not wait out a
    // send.
    let cleared_queue = stop_for_game(
        &data.music_data(),
        guild_id,
        PlaybackOwner::Game,
        crate::music::audit::Actor::from_ctx(&ctx),
    )
    .await?;

    // Best effort: the game exists and owns playback by now, so a lobby card
    // that cannot be edited must not stop its first round from opening.
    let started = GpCard::Started {
        category,
        rounds: opened.total_rounds,
        timer_secs,
        clip,
        reveal,
        round_results,
        cleared_queue,
        capped_from: (opened.total_rounds < rounds).then_some(rounds),
    };
    lobby::redraw(
        &DiscordTransport::of(ctx.serenity_context()),
        setup.message,
        started,
    )
    .await;

    let pb = gp_playback(ctx, guild_id);
    gp_open_round(&pb, opened).await
}

/// Stop what is left in `guild`'s list for a game, as `as_`, once everyone's
/// songs are on their shelves. `true`: there was something.
pub(super) async fn stop_for_game(
    data: &MusicData,
    guild: GuildId,
    as_: PlaybackOwner,
    actor: Actor,
) -> Result<bool, CrackedError> {
    let had = data.queues.len_of(guild) > 0;
    let playing = Playing::Saved;
    let saved = door::empty(data, guild, Emptied::ByItself, playing, actor.clone()).await;
    stop_saved(data, guild, as_, actor.clone(), &saved).await?;
    // A song that arrived while the others were saved stayed. None may play on
    // under a game, so once more.
    let left = data.queues.existing(guild).is_some_and(|queue| {
        let own = |e: &QueueEntry| e.standing == Standing::Own && e.requester_id().is_some();
        queue.entries().iter().any(own)
    });
    if left {
        let saved = door::empty(data, guild, Emptied::ByItself, playing, actor.clone()).await;
        stop_saved(data, guild, as_, actor, &saved).await?;
    }
    Ok(had)
}

/// Stop what is in `guild`'s list, leaving what `saved` says stays.
async fn stop_saved(
    data: &MusicData,
    guild: GuildId,
    as_: PlaybackOwner,
    actor: Actor,
    saved: &Saved,
) -> Result<(), CrackedError> {
    let guard = data.lock_queue(guild, as_, actor).await?;
    if !guard.queue().is_empty() {
        #[expect(
            clippy::disallowed_methods,
            reason = "a game stops any leftover queue as the owner of playback"
        )]
        stop_queue_saved(&guard, saved).await;
    }
    Ok(())
}

/// Join the game being set up, or one that has started (from its next round).
#[poise::command(
    rename = "join",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    ephemeral,
    check = "cmd_check_music"
)]
pub async fn gp_join(ctx: Context<'_>) -> Result<(), Error> {
    let msg = match gp_join_internal(ctx).await {
        Ok(text) => GpCard::Line(text.into()).into(),
        Err(e) => refuse_gp("join", ctx.author().id, ctx.guild_id(), e),
    };
    ctx.send_message(SendMessageParams::new(msg).with_ephemeral(true))
        .await?;
    Ok(())
}

async fn gp_join_internal(ctx: Context<'_>) -> CrackedResult<&'static str> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    let user = ctx.author().id;
    if data.gp_stat_games.contains_key(&guild_id) {
        return Err(CrackedError::Other(
            "📊 Guess the Statistic is only about the people who were in the voice channel when it started.",
        ));
    }
    if !data.gp_is_active(guild_id) {
        let transport = DiscordTransport::of(ctx.serenity_context());
        let cache = &ctx.serenity_context().cache;
        lobby::join(&data, &transport, guild_id, user, |voice| {
            gp_voice_players(cache, guild_id, voice)
        })
        .await?;
        return Ok("🙋 You're in. The game starts when the host presses Start.");
    }
    gp_require_in_game_vc(ctx, guild_id)?;
    Ok(match data.gp_data().gp_join(guild_id, user)? {
        GpJoinOutcome::ThisRound => {
            "🙋 You're in. Send a song for this round with `/aa submit <song>`."
        },
        GpJoinOutcome::NextRound => "🙋 You're in from the next round.",
        GpJoinOutcome::LastRound => {
            "🙋 This is the last round, so you only play if it has to be replayed."
        },
        GpJoinOutcome::AlreadyIn => "You're already in.",
    })
}

/// Secretly submit your song for the current prompt (link or search). Resubmitting replaces it.
#[poise::command(
    rename = "submit",
    category = "Games",
    slash_command,
    guild_only,
    ephemeral,
    check = "cmd_check_music"
)]
pub async fn gp_submit(
    ctx: Context<'_>,
    #[description = "song link or search query."] query: String,
) -> Result<(), Error> {
    // Errors are answered here, ephemerally, rather than through the framework's
    // public error reply.
    let msg = match gp_submit_internal(ctx, query).await {
        Ok(m) => m,
        Err(e) => refuse_gp("submit", ctx.author().id, ctx.guild_id(), e),
    };
    ctx.send_message(SendMessageParams::new(msg).with_ephemeral(true))
        .await?;
    Ok(())
}

/// Answer a refused `/gp` command, and leave the operator a trace of it (#468).
///
/// The reply stays ephemeral at every call site -- a submission is secret, and
/// a vote names the voter. What was missing is the server-side record: a
/// refusal used to leave nothing in the log. 🔑 Logging and building the reply
/// in one function means a new refusal site gets both or neither.
pub(in crate::commands::music::gp) fn refuse_gp(
    command: &'static str,
    user_id: UserId,
    guild_id: Option<GuildId>,
    err: CrackedError,
) -> CrackedMessage {
    tracing::warn!(command, %user_id, ?guild_id, error = %err, "gp: command refused");
    CrackedMessage::from(err)
}

/// How long `/gp submit` looks for the song before it tells Discord the answer
/// is on its way. Discord drops an interaction left unanswered for three
/// seconds, and that clock started before this command did, so the margin is
/// generous.
pub(in crate::commands::music::gp) const GP_SUBMIT_DEFER_AFTER: Duration =
    Duration::from_millis(1500);

pub async fn gp_submit_internal(ctx: Context<'_>, query: String) -> CrackedResult<CrackedMessage> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    let game_vc = gp_require_in_game_vc(ctx, guild_id)?;
    let submission_generation = data
        .gp_data()
        .gp_submission_generation(guild_id, ctx.author().id)?;
    let query = query.trim();
    if query.is_empty() {
        return Err(CrackedError::NoQuery);
    }
    let request = classify(query, None);
    // Resolving a Spotify or Lyra link is an HTTP round trip -- ten seconds or
    // more for Spotify on a cold cache, well past Discord's three-second
    // interaction deadline -- so defer before doing any of it, or the command
    // fails before the answer exists. Only these defer up front: a search or a
    // YouTube link usually answers fast enough that a "thinking" state would
    // be a downgrade.
    if request.needs_lookup() {
        ctx.defer_ephemeral().await?;
    }
    let query_type = resolve_one(request).await?;
    // Usually fast, but not always: when the first search finds nothing the
    // yt-dlp fallback takes four or five seconds, found or not. poise's defer
    // does nothing if the Spotify path above already deferred.
    let track = defer_if_slow(
        data.ct_client.resolve_track(query_type),
        GP_SUBMIT_DEFER_AFTER,
        || async {
            if let Err(e) = ctx.defer_ephemeral().await {
                tracing::warn!("gp: deferring a slow submit in {guild_id}: {e}");
            }
        },
    )
    .await
    .map_err(CrackedError::TrackFail)?;
    let name = author_display_name(ctx).await;
    let title = track.get_title();
    if submission_generation.is_some() && ctx.author_vc() != Some(game_vc) {
        return Err(CrackedError::NotInGameVoiceChannel);
    }
    let vc_members = gp_vc_members(ctx, game_vc);
    let outcome = data.gp_submit_if(
        guild_id,
        ctx.author().id,
        name,
        track,
        &vc_members,
        submission_generation,
    )?;

    // Take the call first: closing commits the shuffle and moves the game to
    // `Playing`, so discovering there is nothing to play on afterwards would
    // strand the round with nothing ever enqueued to advance it.
    if outcome.everyone_in {
        // 🪤 `Voice::channel`, not a registered call (#507). A Call left behind by
        // a join that never completed satisfied `get`, so the window closed and
        // the round was enqueued into a driver connected to nothing -- the
        // "Queued, then silence" #499 fixed on /play. Not connected, the window
        // now stays open rather than closing onto nothing.
        if data.voices.of(guild_id).channel().await.is_some() {
            if let Some(closed) =
                data.gp_close_window_if(guild_id, outcome.generation, &mut rand::rng(), now())
            {
                let pb = gp_playback(ctx, guild_id);
                // Off this task so the ephemeral confirmation isn't held up.
                tokio::spawn(async move {
                    if let Err(e) = gp_after_close(pb, closed).await {
                        tracing::warn!("gp: closing window in {guild_id}: {e}");
                    }
                });
            }
        } else {
            tracing::warn!(
                "gp: everyone is in for {guild_id} but the bot is not connected; \
                 leaving the submission window open"
            );
        }
    }
    Ok(CrackedMessage::GpSubmitted {
        title,
        replaced: outcome.replaced,
        submitted: outcome.submitted,
        of: outcome.of,
    })
}

/// Close submissions early and start playing this round, or close the guessing (host only).
#[poise::command(
    rename = "close",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    check = "cmd_check_music"
)]
pub async fn gp_close(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    if statistic::close(&data, guild_id, ctx.author().id)? {
        courier::reply_as(ctx, GpCard::Line("🔒 Guessing closed.".into()).into(), true).await?;
        return Ok(());
    }
    gp_require_player(ctx, guild_id)?;
    // Take the call *before* closing: `gp_close_window` commits the shuffle and
    // moves the game to `Playing`, and bailing after that would leave the round
    // closed with nothing ever enqueued to advance it.
    data.voices
        .of(guild_id)
        .channel()
        .await
        .ok_or(CrackedError::NotConnected)?;
    let closed = data.gp_close_window(guild_id, ctx.author().id, &mut rand::rng(), now())?;
    if let Err(e) = ctx
        .send_reply(
            CrackedMessage::GpWindowClosed {
                count: closed.count,
            },
            true,
        )
        .await
    {
        tracing::warn!("gp: acknowledging the close in {guild_id}: {e}");
    }
    gp_after_close(gp_playback(ctx, guild_id), closed).await
}

/// End the current song early (host only).
#[poise::command(
    rename = "skip",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    check = "cmd_check_music"
)]
pub async fn gp_skip(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    gp_require_player(ctx, guild_id)?;
    {
        let game = data
            .gp_games
            .get(&guild_id)
            .ok_or(CrackedError::NoGameInProgress)?;
        if game.host != ctx.author().id {
            return Err(CrackedError::NotGameHost.into());
        }
        if game.phase != GpPhase::Playing {
            return Err(CrackedError::GameNotPlaying.into());
        }
    }
    data.voices
        .of(guild_id)
        .channel()
        .await
        .ok_or(CrackedError::NotConnected)?;
    {
        // Locking as `Game` succeeds here because this guild's game already
        // owns playback and has not released it (see
        // `the_owner_can_still_lock_its_own_queue` in lease.rs); `Free` would
        // be refused and the skip would silently do nothing.
        let guard = data
            .lock_queue(
                guild_id,
                PlaybackOwner::Game,
                crate::music::audit::Actor::from_ctx(&ctx),
            )
            .await?;
        if data.queue(guild_id).is_empty() {
            return Err(CrackedError::NothingPlaying.into());
        }
        // stop() fires TrackEvent::End, which is what advances the game.
        #[expect(
            clippy::disallowed_methods,
            reason = "/gp skip is the game owner moving its own round on"
        )]
        force_skip_top_track(&guard).await?;
    }
    ctx.send_reply(CrackedMessage::GpRoundSkipped, true).await?;
    Ok(())
}

/// What a vote command says: `mine` goes to the voter alone, `room` -- if there
/// is anything the room should hear -- to the game's channel, naming nobody.
type GpVoteAnswer = (CrackedMessage, Option<CrackedMessage>);

/// Answer a vote. The voter's confirmation is ephemeral, the same as
/// `/gp submit`'s: a slash reply lands under "*name* used `/gp voteskip`", and
/// who wants a song gone is nobody's business in a game whose whole premise is
/// that people submitted something embarrassing. What the room is told goes to
/// the game's channel as a plain message, so the last voter is not named on
/// that either.
async fn gp_answer_vote(ctx: Context<'_>, (mine, room): GpVoteAnswer) -> Result<(), Error> {
    if ctx.is_prefix() {
        // `ephemeral` is an interaction flag: a prefix invocation gets a public
        // reply, and "you already voted to skip this" names the voter as surely
        // as the vote would have. Answer by DM instead, and if that cannot be
        // delivered say nothing in the channel -- the room's line below still
        // says the vote counted. (The `!gp voteskip` message itself is public;
        // the slash form is the one that keeps a vote to yourself.)
        let dm = ctx
            .author()
            .create_dm_channel(&ctx)
            .await
            .map(|c| c.id.widen());
        let transport = DiscordTransport::of(ctx.serenity_context());
        let sent: Result<(), String> = match dm {
            Ok(dm) => {
                courier::post_message(&transport, dm, &gp_rendered(GpCard::Line(mine.to_string())))
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            },
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = sent {
            tracing::warn!(
                "gp: answering a prefix vote by DM in {:?}: {e}",
                ctx.guild_id()
            );
        }
    } else {
        ctx.send_message(SendMessageParams::new(mine).with_ephemeral(true))
            .await?;
    }
    let Some(room) = room else {
        return Ok(());
    };
    // The vote may have ended the game's last song; then there is no game and
    // nothing to tell anyone.
    let Some(channel) = ctx
        .guild_id()
        .and_then(|guild_id| ctx.data().gp_text_channel(guild_id))
    else {
        return Ok(());
    };
    courier::post_message(
        &DiscordTransport::of(ctx.serenity_context()),
        channel,
        &gp_rendered(GpCard::Line(room.to_string())),
    )
    .await?;
    Ok(())
}

/// Vote to end the current song early -- a majority of the voice channel ends it.
#[poise::command(
    rename = "voteskip",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    ephemeral,
    check = "cmd_check_music"
)]
pub async fn gp_voteskip(ctx: Context<'_>) -> Result<(), Error> {
    // Errors are answered here, ephemerally, rather than through the framework's
    // public error reply: "you already voted to skip this" names the voter as
    // surely as the vote would have.
    let answer = match gp_voteskip_internal(ctx).await {
        Ok(a) => a,
        Err(e) => (
            refuse_gp("voteskip", ctx.author().id, ctx.guild_id(), e),
            None,
        ),
    };
    gp_answer_vote(ctx, answer).await
}

async fn gp_voteskip_internal(ctx: Context<'_>) -> CrackedResult<GpVoteAnswer> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    let game_vc = gp_require_player(ctx, guild_id)?;
    let vc_members = gp_vc_members(ctx, game_vc);
    let name = author_display_name(ctx).await;
    let outcome = data.gp_vote_skip(guild_id, ctx.author().id, name, &vc_members)?;
    let answer = match outcome {
        GpVoteSkipOutcome::Counted { votes, needed } => (
            CrackedMessage::GpVoteSkipCounted { votes, needed },
            Some(CrackedMessage::GpVoteSkipRoom { needed }),
        ),
        GpVoteSkipOutcome::Passed => (
            CrackedMessage::GpVoteSkipCarried,
            Some(CrackedMessage::GpVoteSkipPassed),
        ),
        GpVoteSkipOutcome::OwnSong => (
            CrackedMessage::GpVoteSkipOwnSong,
            Some(CrackedMessage::GpVoteSkipPulled),
        ),
    };
    if !matches!(outcome, GpVoteSkipOutcome::Counted { .. }) {
        data.voices
            .of(guild_id)
            .channel()
            .await
            .ok_or(CrackedError::NotConnected)?;
        // Locking as `Game` succeeds here because this guild's game already
        // owns playback and has not released it (see
        // `the_owner_can_still_lock_its_own_queue` in lease.rs); `Free` would
        // be refused and the skip would silently do nothing.
        let guard = data
            .lock_queue(
                guild_id,
                PlaybackOwner::Game,
                crate::music::audit::Actor::from_ctx(&ctx),
            )
            .await?;
        if data.queue(guild_id).is_empty() {
            return Err(CrackedError::NothingPlaying);
        }
        // stop() fires TrackEvent::End, which is what advances the game.
        #[expect(
            clippy::disallowed_methods,
            reason = "a /gp vote-skip is the game owner moving its own round on"
        )]
        force_skip_top_track(&guard).await?;
    }
    Ok(answer)
}

/// Vote to hear the whole song instead of just the clip -- a majority lets it run.
#[poise::command(
    rename = "votefull",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    ephemeral,
    check = "cmd_check_music"
)]
pub async fn gp_votefull(ctx: Context<'_>) -> Result<(), Error> {
    // Same split as `/gp voteskip`, for the same reason: one pattern, not two.
    let answer = match gp_votefull_internal(ctx).await {
        Ok(a) => a,
        Err(e) => (
            refuse_gp("votefull", ctx.author().id, ctx.guild_id(), e),
            None,
        ),
    };
    gp_answer_vote(ctx, answer).await
}

async fn gp_votefull_internal(ctx: Context<'_>) -> CrackedResult<GpVoteAnswer> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    let game_vc = gp_require_player(ctx, guild_id)?;
    let vc_members = gp_vc_members(ctx, game_vc);
    let name = author_display_name(ctx).await;
    Ok(
        match data.gp_vote_full(guild_id, ctx.author().id, name, &vc_members)? {
            GpVoteFullOutcome::Counted { votes, needed } => (
                CrackedMessage::GpVoteFullCounted { votes, needed },
                Some(CrackedMessage::GpVoteFullRoom { needed }),
            ),
            // Nothing to do to the track: the clip timer checks `play_full` before
            // it stops anything, so letting it run on is simply not stopping it.
            GpVoteFullOutcome::Passed => (
                CrackedMessage::GpVoteFullCarried,
                Some(CrackedMessage::GpVoteFullPassed),
            ),
            // Already carried by an earlier vote: the room heard about it then.
            GpVoteFullOutcome::AlreadyFull => (CrackedMessage::GpVoteFullAlready, None),
        },
    )
}

/// How to play: every game mode, their scoring, and the commands.
#[poise::command(
    rename = "help",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    ephemeral,
    check = "cmd_check_music"
)]
pub async fn gp_help(ctx: Context<'_>) -> Result<(), Error> {
    courier::reply_as(ctx, GpCard::Help.into(), true).await?;
    Ok(())
}

/// The prompt, who has submitted or guessed, likes, and the scores so far.
#[poise::command(
    rename = "status",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    check = "cmd_check_music"
)]
pub async fn gp_status(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    if let Some(card) = statistic::status(&ctx.data(), guild_id, ctx.author_vc())? {
        courier::reply_as(ctx, card.into(), false).await?;
        return Ok(());
    }
    gp_require_player(ctx, guild_id)?;
    let status = ctx.data().gp_status(guild_id)?;
    courier::reply_as(ctx, GpCard::Status((&status).into()).into(), false).await?;
    Ok(())
}

/// Abort the game (host, or anyone who can manage the server).
#[poise::command(
    rename = "end",
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    check = "cmd_check_music"
)]
pub async fn gp_end(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    let is_admin = ctx
        .author_permissions()
        .await
        .map(|p| p.manage_guild())
        .unwrap_or(false);
    if statistic::end(&data, guild_id, ctx.author().id, is_admin)? {
        // The session posts the scoreboard, as it does when the rounds run out.
        let by = author_display_name(ctx).await;
        ctx.send_reply(CrackedMessage::GpEnded { by }, true).await?;
        return Ok(());
    }
    if !data.gp_is_active(guild_id)
        && lobby::end(
            &data,
            &DiscordTransport::of(ctx.serenity_context()),
            guild_id,
            ctx.author().id,
            is_admin,
        )
        .await?
    {
        let by = author_display_name(ctx).await;
        ctx.send_reply(CrackedMessage::GpEnded { by }, true).await?;
        return Ok(());
    }
    // Park and stop, but do not remove: `stop()` only queues the `End`, so removing
    // here would beat it to the map and hand the event to autoplay. The global
    // track-end handler collects the parked game when the `End` actually lands.
    let game = data.gp_park_for_end(guild_id, ctx.author().id, is_admin)?;
    // This is cleanup, and it must reach the queue whether or not the voice
    // connection is complete (#507, unlike `/gp submit`): a stranded call's
    // tracks would start playing in whatever comes next.
    //
    // `gp_park_for_end` only sets a flag -- the game stays in the map,
    // and with it the lease, until `gp_remove_if_parked` collects it in
    // the track-end handler. So the game still owns playback here and
    // this locks as `Game`; `Free` would be refused and the queue would
    // never stop, leaving the parked game with no `End` to collect it.
    let was_playing = {
        let guard = data
            .lock_queue(
                guild_id,
                PlaybackOwner::Game,
                crate::music::audit::Actor::from_ctx(&ctx),
            )
            .await?;
        let playing = !data.queue(guild_id).is_empty();
        #[expect(
            clippy::disallowed_methods,
            reason = "the game owner stopping its own queue, so the parked game's `End` is collected (#507)"
        )]
        stop_queue(&guard).await;
        playing
        // The lease drops with this block, before the replies below.
    };
    if was_playing {
        // If that `End` never reaches the handler, the parked game would outlive
        // the command and keep the guild's music commands blocked.
        gp_spawn_park_backstop((*data).clone(), guild_id, game.started_at);
    } else {
        // Nothing was playing, so no `End` is coming to collect it.
        data.gp_remove(guild_id);
    }
    if game.wrong_prompt.is_some() {
        let controls = if game.phase == GpPhase::Submitting {
            game.rounds
                .get(game.current_round)
                .and_then(|round| round.prompt_message)
        } else {
            game.wrong_prompt_window().and_then(|window| window.message)
        };
        if let Some((channel, message)) = controls {
            let transport = DiscordTransport::of(ctx.serenity_context());
            crack_gp::gp_persist::take_down_components(&transport, guild_id, channel, message)
                .await;
        }
    }
    let by = author_display_name(ctx).await;
    ctx.send_reply(CrackedMessage::GpEnded { by }, true).await?;
    let nothing_played = game.phase == GpPhase::Submitting && game.current_round == 0;
    if !nothing_played {
        courier::reply_as(
            ctx,
            GpCard::Scoreboard {
                scores: user_refs(&game.sorted_scores()),
                title: GP_SCOREBOARD,
                lead: None,
            }
            .into(),
            false,
        )
        .await?;
    }
    Ok(())
}

/// Collect the game `/gp end` parked, if its `End` has not done so within
/// [`GP_PARK_GRACE_SECS`]. Only that game: two `/gp end`s about ten seconds
/// apart put this inside the next game's parked window (#423).
pub(super) fn gp_spawn_park_backstop(data: crate::Data, guild_id: GuildId, started_at: i64) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(GP_PARK_GRACE_SECS)).await;
        if data.gp_collect_parked(guild_id, started_at) {
            tracing::warn!("gp: parked game in {guild_id} was never collected, removing");
        }
    });
}

/// Queue the full songs you saved during Aux Anonymous, outside a game.
#[poise::command(
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    check = "cmd_check_music",
    rename = "saved"
)]
pub async fn gp_saved(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    if ctx.data().gp_voice_channel(guild_id).is_some() {
        return Err(CrackedError::Other("Wait until the game ends to play saved songs.").into());
    }
    let pool = ctx
        .data()
        .database_pool
        .clone()
        .ok_or(CrackedError::NoDatabasePool)?;
    let tracks = crate::db::gp_saved::load(&pool, ctx.author().id.get() as i64).await?;
    if tracks.is_empty() {
        courier::reply_as(
            ctx,
            GpCard::Line(
                "Your saved list is empty. Use 💾 Save during an Aux Anonymous song.".into(),
            )
            .into(),
            true,
        )
        .await?;
        return Ok(());
    }
    crate::commands::music_utils::voice_or_join_author(ctx).await?;
    let reply = courier::reply_as(
        ctx,
        GpCard::Line("Queuing your saved songs.".into()).into(),
        true,
    )
    .await?;
    // Through the list loader, as playlists load: every song takes its place
    // at once, the lookups run in parallel, and the reply ends with what was
    // queued and what could not be found.
    let queries = tracks
        .into_iter()
        .map(crack_types::QueryType::VideoLink)
        .collect();
    let mut trace = crate::music::queue::PlayTrace::default();
    let loaded = crate::music::queue::queue_keyword_list(
        ctx,
        queries,
        crack_music::music::guild_queue::Place::Back,
        &reply,
        &mut trace,
    )
    .await;
    if let Err(err) = &loaded {
        tracing::warn!("aa saved: queuing failed: {err}");
        crate::config::note_command_failed(&ctx.command().qualified_name);
    }
    // The songs are queued by now: a lost edit must not fail the command.
    if let Err(err) = crate::music::queue::say_list_end(
        &courier::PoiseReplies(ctx),
        &reply,
        trace.list.as_ref(),
        loaded.err(),
    )
    .await
    {
        tracing::warn!("aa saved: could not end the reply: {err}");
    }
    crate::music::queue::tell_privately(
        &courier::PoiseReplies(ctx),
        trace.notes.lines(ctx.data().rules.limit),
    )
    .await;
    Ok(())
}

/// Allow or stop Guess the Statistic here. It shows who queued what (Manage Server).
#[poise::command(
    category = "Games",
    slash_command,
    prefix_command,
    guild_only,
    required_permissions = "MANAGE_GUILD",
    check = "cmd_check_music",
    rename = "statistic"
)]
pub async fn gp_statistic(
    ctx: Context<'_>,
    #[description = "true to allow the mode on this server, false to stop it. Empty shows the setting."]
    allow: Option<bool>,
) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let text = statistic::setting(&ctx.data(), guild_id, ctx.author().id, allow).await?;
    // In the channel for everyone: it is their history.
    courier::reply_as(ctx, GpCard::Line(text.into()).into(), false).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::stop_for_game;
    use crate::music::PlaybackOwner;
    use ::serenity::all::{ChannelId, GuildId, UserId};
    use crack_music::music::{
        turn::Turn,
        view::{Requester, Standing},
    };
    use crack_music::{
        music::{
            audit::{Actor, BotReason},
            door,
            ops::test_support::test_music_data_in,
            player::PlaySource,
            queue,
            shelf::Whereabouts,
        },
        saved_song::SavedSong,
    };

    /// A song that arrives while the others are being saved plays on under no
    /// game.
    #[tokio::test]
    async fn a_song_that_arrives_while_a_game_starts_is_stopped_too() {
        const GUILD: GuildId = GuildId::new(1);
        let data = test_music_data_in(ChannelId::new(5));
        let by = Actor::bot(BotReason::Game);
        let track = |name: &str, who| {
            let url = format!("https://example.invalid/{name}");
            let meta = songbird::input::AuxMetadata {
                title: Some(name.to_owned()),
                source_url: Some(url.clone()),
                ..Default::default()
            };
            queue::new_track(PlaySource::url(url), Some(meta), Some(who))
        };
        for (who, name) in [(UserId::new(1), "a0"), (UserId::new(1), "a1")] {
            let new = track(name, who);
            door::adding(&data, who, GUILD, by.clone(), async |guard, turn| {
                queue::enqueue_track_back(guard, turn, new).await;
                Ok(())
            })
            .await
            .unwrap();
        }
        data.claim_playback(GUILD, PlaybackOwner::Game).unwrap();
        // Holding the first one's shelf stops the saving half way.
        let held = data.slots.open(UserId::new(1)).await.unwrap();
        let late = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let guard = data
                .lock_queue(GUILD, PlaybackOwner::Game, by.clone())
                .await
                .unwrap();
            let owner = Requester::User(UserId::new(2));
            let turn = Turn::resumed(owner, Standing::Own);
            queue::enqueue_track_back(&guard, &turn, track("late", UserId::new(2))).await;
            drop(guard);
            drop(held);
        };
        let (had, ()) = tokio::join!(
            stop_for_game(&data, GUILD, PlaybackOwner::Game, by.clone()),
            late
        );
        assert!(had.unwrap());
        assert_eq!(data.queues.len_of(GUILD), 0);
    }

    /// A starting game, which owns playback already: everyone's songs go to
    /// their shelves, the host's too, and the list is empty.
    #[tokio::test]
    async fn a_game_saves_everyones_queue_and_stops_what_was_there() {
        const GUILD: GuildId = GuildId::new(1);
        let data = test_music_data_in(ChannelId::new(5));
        let people = [UserId::new(1), UserId::new(2)];
        let by = Actor::bot(BotReason::Game);
        for (n, who) in people.into_iter().enumerate() {
            for song in 0..=n {
                let url = format!("https://example.invalid/{n}-{song}");
                let meta = songbird::input::AuxMetadata {
                    title: Some(url.clone()),
                    source_url: Some(url.clone()),
                    ..Default::default()
                };
                let track = queue::new_track(PlaySource::url(url), Some(meta), Some(who));
                door::adding(&data, who, GUILD, by.clone(), async |guard, turn| {
                    queue::enqueue_track_back(guard, turn, track).await;
                    Ok(())
                })
                .await
                .unwrap();
            }
        }
        data.claim_playback(GUILD, PlaybackOwner::Game).unwrap();
        let had = stop_for_game(&data, GUILD, PlaybackOwner::Game, by.clone()).await;
        assert!(had.unwrap());
        assert_eq!(data.queues.len_of(GUILD), 0);
        // The first one's only song was playing, and is saved with the rest.
        for (who, songs) in [(people[0], Some(1)), (people[1], Some(2))] {
            let slot = data.slots.open(who).await.unwrap();
            let parked = slot.slot().map(|queue| match &queue.at {
                Whereabouts::Parked { songs, .. } => songs.iter().map(SavedSong::metadata).count(),
                Whereabouts::Active { .. } => panic!("still active"),
            });
            assert_eq!(parked, songs, "{who}");
        }
        let had = stop_for_game(&data, GUILD, PlaybackOwner::Game, by).await;
        assert!(!had.unwrap(), "nothing was there");
    }
}
