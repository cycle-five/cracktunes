//! Voice clips and private guesses for Finish the Lyrics.

mod playback;

use self::playback::play_clip;
use crate::{
    commands::{cmd_check_music, get_call_or_join_author},
    errors::CrackedError,
    messaging::{
        courier,
        render::Rendered,
        transport::{DiscordModalPress, DiscordPress, DiscordTransport, Press},
    },
    music::{audit::Actor, from_ctx::ActorFromCtx, PlaybackOwner},
    poise_ext::PoiseContextExt,
    Context, Data, Error,
};
use crack_model::{Button, ButtonStyle, Row};
use dashmap::mapref::entry::Entry;
use poise::Modal as _;
use rand::seq::SliceRandom;
use serde::Deserialize;
use serenity::all::{
    ChannelId, ComponentInteraction, Context as SerenityContext, CreateInteractionResponse,
    GenericChannelId, GuildId, ModalInteraction, UserId,
};
use serenity::small_fixed_array::FixedString;
use songbird::Call;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{
    sync::{watch, Mutex},
    time::{self, Instant},
};

pub(crate) const GUESS_PREFIX: &str = "finishlyrics:";
const MAX_CONSECUTIVE_CLIP_FAILURES: usize = 3;
const DISNEY_CLASSICS: &str = "disney-classics";
const DISNEY_CLASSICS_LAST_YEAR: u16 = 2016;
const DECADE_PACKS: [(&str, u16); 4] = [
    ("80s", 1980),
    ("90s", 1990),
    ("2000s", 2000),
    ("2010s", 2010),
];

#[derive(Deserialize)]
struct Pack {
    id: String,
    name: String,
    rounds_per_game: usize,
    answer_window_seconds: u64,
    cards: Vec<Card>,
}

#[derive(Clone, Deserialize)]
struct Card {
    id: String,
    song: String,
    #[serde(flatten)]
    recording: Recording,
    accepted_answers: Vec<String>,
    distractors: [String; 3],
    youtube_url: String,
    clip_start_ms: u64,
    clip_cutoff_ms: u64,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Recording {
    Film { film: String, year: u16 },
    Artist { artist: String, year: u16 },
}

impl Card {
    fn hint(&self) -> String {
        match &self.recording {
            Recording::Film { film, .. } => format!("Film **{film}**"),
            Recording::Artist { year, .. } => format!("Released in **{year}**"),
        }
    }

    fn credit(&self) -> String {
        let song = &self.song;
        match &self.recording {
            Recording::Film { film, .. } => format!("*{song}* from *{film}*"),
            Recording::Artist { artist, year } => format!("*{song}* by **{artist}** ({year})"),
        }
    }

    fn shuffled_choices(&'static self, answer: &'static str, rng: &mut impl rand::Rng) -> Choices {
        let [first, second, third] = self.distractors.each_ref();
        let mut choices = [answer, first.as_str(), second.as_str(), third.as_str()];
        choices.shuffle(rng);
        choices
    }
}

static PACKS: LazyLock<Vec<Pack>> = LazyLock::new(|| {
    let sources = [
        include_str!("packs/disney.json"),
        include_str!("packs/green-day.json"),
        include_str!("packs/80s.json"),
        include_str!("packs/90s.json"),
        include_str!("packs/2000s.json"),
        include_str!("packs/2010s.json"),
    ];
    let mut packs: Vec<Pack> = sources
        .into_iter()
        .map(|source| serde_json::from_str(source).expect("valid Finish the Lyrics pack"))
        .collect();
    let mut classics: Pack = serde_json::from_str(include_str!("packs/disney-classics.json"))
        .expect("valid Disney Classics pack");
    classics.cards.extend(
        packs.iter()
            .filter(|pack| pack.id == "disney")
            .flat_map(|pack| &pack.cards)
            .filter(|card| matches!(card.recording, Recording::Film { year, .. } if year <= DISNEY_CLASSICS_LAST_YEAR))
            .cloned(),
    );
    packs.push(classics);
    let cards = packs
        .iter()
        .filter(|pack| DECADE_PACKS.iter().any(|(id, _)| pack.id == *id))
        .flat_map(|pack| pack.cards.iter().cloned())
        .collect();
    packs.push(Pack {
        id: "top-hits".to_owned(),
        name: "Top Hits".to_owned(),
        rounds_per_game: 5,
        answer_window_seconds: 20,
        cards,
    });
    packs
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, poise::ChoiceParameter)]
enum AnswerMode {
    #[default]
    #[name = "typed"]
    Typed,
    #[name = "multiple-choice"]
    MultipleChoice,
}

type Choices = [&'static str; 4];

#[derive(Clone)]
pub(crate) struct LyricsGame {
    id: u64,
    host: UserId,
    voice: ChannelId,
    text: GenericChannelId,
    cancel: watch::Sender<bool>,
    round: Option<Round>,
    scores: HashMap<UserId, u32>,
}

#[derive(Clone)]
struct Round {
    number: usize,
    card: &'static Card,
    choices: Option<Choices>,
    deadline: Option<Instant>,
    guessed: HashSet<UserId>,
    correct: usize,
}

#[derive(poise::Modal)]
#[name = "Finish the Lyrics"]
struct GuessModal {
    #[name = "Missing words"]
    #[min_length = 1]
    #[max_length = 100]
    answer: Option<FixedString<u16>>,
}

/// Hear a song cut off mid-lyric and finish the line.
#[poise::command(
    category = "Games",
    slash_command,
    guild_only,
    subcommands("finishlyrics_start", "finishlyrics_end"),
    subcommand_required
)]
pub(crate) async fn finishlyrics(_: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Start a voice game in your current voice channel.
#[poise::command(slash_command, guild_only, rename = "start", check = "cmd_check_music")]
async fn finishlyrics_start(
    ctx: Context<'_>,
    #[description = "Song pack"]
    #[choices(
        "disney",
        "disney-classics",
        "green-day",
        "top-hits",
        "80s",
        "90s",
        "2000s",
        "2010s"
    )]
    pack: Option<&str>,
    #[description = "How players submit their guesses"] mode: Option<AnswerMode>,
) -> Result<(), Error> {
    let requested = pack.unwrap_or("disney");
    let pack = PACKS
        .iter()
        .find(|pack| pack.id == requested)
        .ok_or("Unknown Finish the Lyrics pack.")?;
    let guild = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    if data.playback_owner(guild) != PlaybackOwner::Free {
        return Err(CrackedError::GameInProgress.into());
    }

    let voice = ctx.author_vc().ok_or(CrackedError::NotConnected)?;
    ctx.defer_ephemeral().await?;
    // A walk-on theme plays outside the public queue and may also disconnect
    // an idle call. Serialize the game claim with that work.
    let theme_turn = data
        .economy
        .try_theme_guard(guild)
        .ok_or("Try again after the walk-on theme finishes.")?;
    let call = get_call_or_join_author(ctx).await?;
    let id = ctx.id();
    let (cancel, cancelled) = watch::channel(false);
    let text = ctx.channel_id();
    {
        let _guard = data
            .lock_queue(guild, PlaybackOwner::Free, Actor::from_ctx(&ctx))
            .await?;
        let handler = call.lock().await;
        if handler.current_channel().map(|channel| channel.get()) != Some(voice.get()) {
            return Err(CrackedError::WrongVoiceChannel.into());
        }
        if !handler.queue().is_empty() {
            return Err(
                "Finish the Lyrics needs an idle music queue. Start it after the queue ends."
                    .into(),
            );
        }
        match data.finish_lyrics_games.entry(guild) {
            Entry::Occupied(_) => return Err("Finish the Lyrics is already running.".into()),
            Entry::Vacant(slot) => {
                data.claim_playback(guild, PlaybackOwner::FinishLyrics)?;
                slot.insert(LyricsGame {
                    id,
                    host: ctx.author().id,
                    voice,
                    text,
                    cancel,
                    round: None,
                    scores: HashMap::new(),
                });
            },
        }
    }

    drop(theme_turn);

    let session = Session {
        id,
        guild,
        text,
        data: data.clone(),
        call,
        transport: DiscordTransport::of(ctx.serenity_context()),
        cancelled,
        mode: mode.unwrap_or_default(),
    };
    tokio::spawn(session.run(pack));
    courier::reply_rendered(
        ctx,
        Rendered::text(format!("Started **{}** in <#{voice}>.", pack.name)),
        true,
    )
    .await?;
    Ok(())
}

/// End the current game. Only the host can end it.
#[poise::command(slash_command, guild_only, rename = "end")]
async fn finishlyrics_end(ctx: Context<'_>) -> Result<(), Error> {
    let guild = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    let data = ctx.data();
    {
        let game = data
            .finish_lyrics_games
            .get(&guild)
            .ok_or("There’s no Finish the Lyrics game running.")?;
        if game.host != ctx.author().id {
            return Err(CrackedError::NotGameHost.into());
        }
        game.cancel.send_replace(true);
    }
    courier::reply_rendered(ctx, Rendered::text("Ending Finish the Lyrics."), true).await?;
    Ok(())
}

pub(crate) fn cancel_if_voice_changed(data: &Data, guild: GuildId, voice: Option<ChannelId>) {
    if let Some(game) = data.finish_lyrics_games.get(&guild) {
        if voice != Some(game.voice) {
            game.cancel.send_replace(true);
        }
    }
}

struct Session {
    id: u64,
    guild: GuildId,
    text: GenericChannelId,
    data: Arc<Data>,
    call: Arc<Mutex<Call>>,
    transport: DiscordTransport,
    cancelled: watch::Receiver<bool>,
    mode: AnswerMode,
}

impl Session {
    async fn run(mut self, pack: &'static Pack) {
        let result = self.run_rounds(pack).await;
        let scores = match self.data.finish_lyrics_games.entry(self.guild) {
            Entry::Occupied(slot) if slot.get().id == self.id => {
                let game = slot.remove();
                self.data.release_playback(self.guild);
                game.scores
            },
            _ => return,
        };
        let text = if *self.cancelled.borrow() {
            "Finish the Lyrics ended.".to_owned()
        } else {
            match result {
                Ok(played) if played == pack.rounds_per_game => scoreboard(scores),
                Ok(played) => format!(
                    "Couldn’t complete all the audio rounds. Played {played}/{} rounds.\n{}",
                    pack.rounds_per_game,
                    scoreboard(scores)
                ),
                Err(error) => {
                    tracing::warn!(guild = %self.guild, pack = %pack.id, "{error}");
                    "Finish the Lyrics ended because I couldn’t update the round.".to_owned()
                },
            }
        };
        if let Err(error) = self.post(text).await {
            tracing::debug!(guild = %self.guild, ?error, "posting Finish the Lyrics result failed");
        }
    }

    async fn run_rounds(&mut self, pack: &'static Pack) -> Result<usize, Error> {
        let mut cards: Vec<_> = pack.cards.iter().collect();
        cards.shuffle(&mut rand::rng());
        let total = pack.rounds_per_game;
        let mut played = 0;
        let mut clip_failures = 0;
        for card in cards {
            if played == total || *self.cancelled.borrow() {
                break;
            }
            let answer = card
                .accepted_answers
                .first()
                .ok_or("Lyrics card has no answer")?;
            let number = played + 1;
            let heading = format!("**{} · Round {number}/{total}**", pack.name);
            let message = self
                .post(format!(
                    "{heading}\nListen in voice and finish the line when the audio cuts."
                ))
                .await
                .map_err(|error| format!("posting lyrics round: {error:?}"))?;

            match play_clip(
                &self.data,
                self.guild,
                &self.call,
                &card.youtube_url,
                Duration::from_millis(card.clip_start_ms),
                Duration::from_millis(card.clip_cutoff_ms),
                &mut self.cancelled,
            )
            .await
            {
                Ok(true) if !*self.cancelled.borrow() => clip_failures = 0,
                Ok(_) => {
                    self.edit(
                        message,
                        Rendered::text(format!("{heading}\nRound cancelled.")),
                    )
                    .await?;
                    break;
                },
                Err(error) => {
                    tracing::warn!(guild = %self.guild, song = %card.id, "{error}");
                    self.edit(
                        message,
                        Rendered::text(format!("{heading}\nThe clip couldn’t play.")),
                    )
                    .await?;
                    clip_failures += 1;
                    if clip_failures == MAX_CONSECUTIVE_CLIP_FAILURES {
                        break;
                    }
                    continue;
                },
            }

            let choices = match self.mode {
                AnswerMode::Typed => None,
                AnswerMode::MultipleChoice => Some(card.shuffled_choices(answer, &mut rand::rng())),
            };
            self.data
                .finish_lyrics_games
                .get_mut(&self.guild)
                .ok_or("Finish the Lyrics session ended")?
                .round = Some(Round {
                number,
                card,
                choices,
                deadline: None,
                guessed: HashSet::new(),
                correct: 0,
            });
            let prompt = if choices.is_some() {
                "Which words come next?".to_owned()
            } else {
                let word_count = answer.split_whitespace().count();
                format!("What {word_count} words come next?")
            };
            let content = format!(
                "{heading}\n{prompt}\n{}\nYou have {} seconds.",
                card.hint(),
                pack.answer_window_seconds
            );
            self.edit(
                message,
                Rendered::text(content).with_rows(round_rows(self.id, number, choices)),
            )
            .await?;

            let deadline = Instant::now() + Duration::from_secs(pack.answer_window_seconds);
            if let Some(mut game) = self.data.finish_lyrics_games.get_mut(&self.guild) {
                if let Some(round) = &mut game.round {
                    round.deadline = Some(deadline);
                }
            }
            if !*self.cancelled.borrow() {
                tokio::select! {
                    () = time::sleep_until(deadline) => {},
                    _ = self.cancelled.changed() => {},
                }
            }
            let round = self
                .data
                .finish_lyrics_games
                .get_mut(&self.guild)
                .and_then(|mut game| game.round.take())
                .ok_or("Finish the Lyrics round ended")?;
            if *self.cancelled.borrow() {
                self.edit(
                    message,
                    Rendered::text(format!("{heading}\nRound cancelled.")),
                )
                .await?;
                break;
            }
            self.edit(
                message,
                Rendered::text(format!(
                    "{heading}\nThe missing words were **{answer}**.\n{}\n{} correct",
                    card.credit(),
                    round.correct
                )),
            )
            .await?;
            played += 1;
        }
        Ok(played)
    }

    async fn post(
        &self,
        content: String,
    ) -> Result<serenity::all::MessageId, crate::messaging::transport::TransportError> {
        courier::post_message(&self.transport, self.text, &Rendered::text(content)).await
    }

    async fn edit(&self, message: serenity::all::MessageId, out: Rendered) -> Result<(), Error> {
        courier::edit_rendered_message(&self.transport, self.text, message, out)
            .await
            .map_err(|error| format!("editing lyrics round: {error:?}").into())
    }
}

fn round_rows(game_id: u64, number: usize, choices: Option<Choices>) -> Vec<Row> {
    let id = format!("{GUESS_PREFIX}{game_id}:{number}");
    let row = |id, label: &str, style| {
        Row::Buttons(vec![Button {
            id,
            label: Some(label.to_owned()),
            emoji: None,
            style,
            disabled: false,
        }])
    };
    match choices {
        None => vec![row(id, "Submit lyric", ButtonStyle::Primary)],
        Some(choices) => choices
            .into_iter()
            .enumerate()
            .map(|(index, choice)| row(format!("{id}:{index}"), choice, ButtonStyle::Secondary))
            .collect(),
    }
}

fn scoreboard(scores: HashMap<UserId, u32>) -> String {
    const MAX_DISPLAYED_SCORES: usize = 50;
    let mut scores: Vec<_> = scores.into_iter().collect();
    scores.sort_unstable_by_key(|(user, score)| (std::cmp::Reverse(*score), *user));
    let mut text = "**Finish the Lyrics results**".to_owned();
    if scores.is_empty() {
        text.push_str("\nNo points scored.");
    }
    use std::fmt::Write;
    for (user, score) in scores.iter().take(MAX_DISPLAYED_SCORES) {
        let _ = write!(text, "\n<@{user}> · {score}");
    }
    if scores.len() > MAX_DISPLAYED_SCORES {
        let _ = write!(text, "\nShowing the top {MAX_DISPLAYED_SCORES} players.");
    }
    text
}

#[derive(Clone, Copy)]
struct GuessInteraction {
    guild: Option<GuildId>,
    text: GenericChannelId,
    user: UserId,
    game_id: u64,
    round: usize,
    choice: Option<usize>,
}

impl GuessInteraction {
    fn parse(
        custom_id: &str,
        guild: Option<GuildId>,
        text: GenericChannelId,
        user: UserId,
    ) -> Option<Self> {
        let (game_id, rest) = custom_id.strip_prefix(GUESS_PREFIX)?.split_once(':')?;
        let (round, choice) = match rest.split_once(':') {
            Some((round, choice)) => (round, Some(choice.parse().ok()?)),
            None => (rest, None),
        };
        Some(Self {
            guild,
            text,
            user,
            game_id: game_id.parse().ok()?,
            round: round.parse().ok()?,
            choice,
        })
    }

    fn voice_channel(self, ctx: &SerenityContext) -> Option<ChannelId> {
        let guild = self.guild?.to_guild_cached(&ctx.cache)?;
        guild.voice_states.get(&self.user)?.channel_id
    }

    fn check(
        self,
        game: &LyricsGame,
        user_voice: Option<ChannelId>,
    ) -> Result<&Round, &'static str> {
        if game.id != self.game_id || game.text != self.text || *game.cancel.borrow() {
            return Err("That round has closed.");
        }
        let round = game.round.as_ref().ok_or("That round has closed.")?;
        if round.number != self.round || round.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err("That round has closed.");
        }
        if user_voice != Some(game.voice) {
            return Err("Join the game’s voice channel to guess.");
        }
        if round.guessed.contains(&self.user) {
            return Err("You already submitted a guess this round.");
        }
        Ok(round)
    }
}

enum Submission<'a> {
    Typed(&'a str),
    Choice(usize),
}

impl LyricsGame {
    fn submit(
        &mut self,
        guess: GuessInteraction,
        user_voice: Option<ChannelId>,
        submission: Submission<'_>,
    ) -> Result<(), &'static str> {
        let round = guess.check(self, user_voice)?;
        let answer = match (submission, round.choices.as_ref()) {
            (Submission::Typed(answer), None) => answer,
            (Submission::Choice(index), Some(choices)) => choices
                .get(index)
                .copied()
                .ok_or("That answer option is unavailable.")?,
            _ => return Err("Use the answer controls on the current round."),
        };
        let answer = normalize(answer);
        if answer.is_empty() {
            return Err("Enter the missing words to submit a guess.");
        }
        let correct = round
            .card
            .accepted_answers
            .iter()
            .any(|accepted| normalize(accepted) == answer);
        let round = self.round.as_mut().ok_or("That round has closed.")?;
        round.guessed.insert(guess.user);
        if correct {
            round.correct += 1;
            *self.scores.entry(guess.user).or_default() += 1;
        }
        Ok(())
    }
}

pub(crate) async fn handle_button(
    data: &Data,
    ctx: &SerenityContext,
    button: &ComponentInteraction,
) -> Result<(), Error> {
    let response = (|| {
        let guess = GuessInteraction::parse(
            &button.data.custom_id,
            button.guild_id,
            button.channel_id,
            button.user.id,
        )
        .ok_or("That round has closed.")?;
        let voice = guess.voice_channel(ctx);
        let mut game = guess
            .guild
            .and_then(|guild| data.finish_lyrics_games.get_mut(&guild))
            .ok_or("That round has closed.")?;
        if let Some(index) = guess.choice {
            game.submit(guess, voice, Submission::Choice(index))?;
            return Ok(Some("Guess submitted."));
        }
        if guess.check(&game, voice)?.choices.is_some() {
            return Err("Use the answer options on the current round.");
        }
        Ok(None)
    })();
    let press = DiscordPress {
        http: &ctx.http,
        interaction: button,
    };
    match response {
        Ok(Some(text)) | Err(text) => press.respond(Rendered::text(text), true).await?,
        Ok(None) => {
            let CreateInteractionResponse::Modal(modal) =
                GuessModal::create(None, button.data.custom_id.to_string())
            else {
                return Err("could not create the lyric guess modal".into());
            };
            press.open_modal(modal).await?;
        },
    }
    Ok(())
}

pub(crate) async fn handle_modal(
    data: &Data,
    ctx: &SerenityContext,
    modal: &ModalInteraction,
) -> Result<(), Error> {
    let response = (|| {
        let guess = GuessInteraction::parse(
            &modal.data.custom_id,
            modal.guild_id,
            modal.channel_id,
            modal.user.id,
        )
        .filter(|guess| guess.choice.is_none())
        .ok_or("That round has closed.")?;
        let voice = guess.voice_channel(ctx);
        let mut game = guess
            .guild
            .and_then(|guild| data.finish_lyrics_games.get_mut(&guild))
            .ok_or("That round has closed.")?;
        let answer = GuessModal::parse(modal.data.clone())
            .answer
            .ok_or("Enter the missing words to submit a guess.")?;
        game.submit(guess, voice, Submission::Typed(&answer))?;
        Ok("Guess submitted.")
    })()
    .unwrap_or_else(|message| message);
    DiscordModalPress {
        http: &ctx.http,
        interaction: modal,
    }
    .respond(Rendered::text(response), true)
    .await?;
    Ok(())
}

fn normalize(answer: &str) -> String {
    let filtered: String = answer
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .flat_map(char::to_lowercase)
        .collect();
    filtered.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, SeedableRng};

    #[test]
    fn every_pack_can_play_five_distinct_rounds() {
        for pack in PACKS.iter() {
            assert_eq!(pack.answer_window_seconds, 20, "{}", pack.id);
            assert_eq!(pack.rounds_per_game, 5, "{}", pack.id);
            assert!(pack.cards.len() >= pack.rounds_per_game, "{}", pack.id);
            let mut songs = HashSet::new();
            let mut urls = HashSet::new();
            for card in &pack.cards {
                assert!(songs.insert(&card.id), "{}", card.id);
                assert!(urls.insert(&card.youtube_url), "{}", card.id);
                assert!(card
                    .youtube_url
                    .starts_with("https://www.youtube.com/watch?v="));
                let length = card.clip_cutoff_ms.checked_sub(card.clip_start_ms).unwrap();
                assert!((1_000..=30_000).contains(&length), "{}", card.id);
                let answer = normalize(card.accepted_answers.first().unwrap());
                assert!(!answer.is_empty(), "{}", card.id);
                assert_ne!(normalize(&card.song), answer, "{}", card.id);
                assert!(
                    card.accepted_answers[0].encode_utf16().count() <= 80,
                    "{}",
                    card.id
                );
                let mut distinct = HashSet::new();
                for distractor in &card.distractors {
                    let option = normalize(distractor);
                    assert!(
                        !option.is_empty() && distractor.encode_utf16().count() <= 80,
                        "{}",
                        card.id
                    );
                    assert!(
                        !card
                            .accepted_answers
                            .iter()
                            .any(|answer| normalize(answer) == option),
                        "{}",
                        card.id
                    );
                    assert!(distinct.insert(option), "{}", card.id);
                }
            }
        }
    }

    #[test]
    fn public_pack_choices_match_the_catalog() {
        let command = finishlyrics();
        let start = command
            .subcommands
            .iter()
            .find(|cmd| cmd.name == "start")
            .unwrap();
        let pack = start
            .parameters
            .iter()
            .find(|parameter| parameter.name == "pack")
            .unwrap();
        let choices: HashSet<&str> = pack
            .choices
            .iter()
            .map(|choice| choice.name.as_ref())
            .collect();
        let ids: HashSet<&str> = PACKS.iter().map(|pack| pack.id.as_str()).collect();
        assert_eq!(choices, ids);
        assert_eq!(ids.len(), PACKS.len());
        let mode = start
            .parameters
            .iter()
            .find(|parameter| parameter.name == "mode")
            .unwrap();
        let modes: Vec<&str> = mode
            .choices
            .iter()
            .map(|choice| choice.name.as_ref())
            .collect();
        assert_eq!(modes, ["typed", "multiple-choice"]);
        assert!(!mode.required);
        assert_eq!(AnswerMode::default(), AnswerMode::Typed);
    }

    #[test]
    fn disney_classics_includes_frozen_moana_and_the_mermaid_sequel() {
        let pack = PACKS
            .iter()
            .find(|pack| pack.id == DISNEY_CLASSICS)
            .unwrap();
        assert!(pack.cards.len() >= 25);
        let films: HashSet<_> = pack
            .cards
            .iter()
            .map(|card| match &card.recording {
                Recording::Film { film, year } if *year <= DISNEY_CLASSICS_LAST_YEAR => {
                    film.as_str()
                },
                _ => panic!("{} falls outside the Disney Classics cutoff", card.id),
            })
            .collect();
        assert!(films.contains("Frozen"));
        assert!(films.contains("Moana"));
        assert!(films.contains("The Little Mermaid II: Return to the Sea"));
    }

    #[test]
    fn choice_buttons_use_shuffled_labels_and_only_expose_indices() {
        let card = &PACKS[0].cards[0];
        let answer = card.accepted_answers[0].as_str();
        let options = card.shuffled_choices(answer, &mut StdRng::seed_from_u64(13));
        let rows = round_rows(10, 2, Some(options));
        assert_eq!(rows.len(), 4);
        for (index, (row, option)) in rows.iter().zip(options).enumerate() {
            let Row::Buttons(buttons) = row else {
                panic!("each option gets a button row");
            };
            let [button] = buttons.as_slice() else {
                panic!("each option gets one button");
            };
            assert_eq!(button.id, format!("finishlyrics:10:2:{index}"));
            assert_eq!(button.label.as_deref(), Some(option));
            assert_eq!(button.style, ButtonStyle::Secondary);
        }
        assert_eq!(
            options.iter().filter(|&&choice| choice == answer).count(),
            1
        );
    }

    #[test]
    fn only_one_valid_choice_per_player_scores_and_stale_buttons_are_rejected() {
        let card = &PACKS[0].cards[0];
        let answer = card.accepted_answers[0].as_str();
        let options = card.shuffled_choices(answer, &mut StdRng::seed_from_u64(7));
        let correct = options.iter().position(|option| *option == answer).unwrap();
        let incorrect = (correct + 1) % options.len();
        let voice = ChannelId::new(2);
        let text = GenericChannelId::new(3);
        let alice = UserId::new(4);
        let bob = UserId::new(5);
        let (cancel, _) = watch::channel(false);
        let mut game = LyricsGame {
            id: 10,
            host: alice,
            voice,
            text,
            cancel,
            round: Some(Round {
                number: 2,
                card,
                choices: Some(options),
                deadline: Some(Instant::now() + Duration::from_secs(20)),
                guessed: HashSet::new(),
                correct: 0,
            }),
            scores: HashMap::new(),
        };
        let guess = |id, number, player, choice| {
            GuessInteraction::parse(
                &format!("finishlyrics:{id}:{number}:{choice}"),
                Some(GuildId::new(1)),
                text,
                player,
            )
            .unwrap()
        };
        let valid = guess(10, 2, alice, correct);
        assert!(game
            .submit(
                guess(9, 2, alice, correct),
                Some(voice),
                Submission::Choice(correct)
            )
            .is_err());
        assert!(game
            .submit(
                guess(10, 1, alice, correct),
                Some(voice),
                Submission::Choice(correct)
            )
            .is_err());
        assert!(game
            .submit(valid, None, Submission::Choice(correct))
            .is_err());
        assert!(game
            .submit(valid, Some(voice), Submission::Choice(4))
            .is_err());
        assert!(game
            .submit(valid, Some(voice), Submission::Typed(answer))
            .is_err());
        game.submit(valid, Some(voice), Submission::Choice(correct))
            .unwrap();
        assert!(game
            .submit(valid, Some(voice), Submission::Choice(correct))
            .is_err());
        game.submit(
            guess(10, 2, bob, incorrect),
            Some(voice),
            Submission::Choice(incorrect),
        )
        .unwrap();
        assert_eq!(game.scores, HashMap::from([(alice, 1)]));
        assert_eq!(game.round.unwrap().correct, 1);
    }

    #[test]
    fn top_hits_uses_the_decade_cards() {
        let top_hits = PACKS.iter().find(|pack| pack.id == "top-hits").unwrap();
        let mut decade_urls = HashSet::new();
        for (id, year_start) in DECADE_PACKS {
            let decade = PACKS.iter().find(|pack| pack.id == id).unwrap();
            for card in &decade.cards {
                assert!(
                    matches!(
                        card.recording,
                    Recording::Artist { year, .. } if (year_start..year_start + 10).contains(&year)
                    ),
                    "{}",
                    card.id
                );
                assert!(decade_urls.insert(&card.youtube_url), "{}", card.id);
            }
        }
        let top_hit_urls: HashSet<_> = top_hits
            .cards
            .iter()
            .map(|card| &card.youtube_url)
            .collect();
        assert_eq!(top_hit_urls, decade_urls);
    }

    #[test]
    fn guess_ignores_case_punctuation_and_extra_spaces() {
        assert_eq!(normalize("  I'll  GO! "), normalize("I’ll go"));
        assert_eq!(normalize("out-of-you"), normalize("out of you"));
        assert_ne!(normalize("went"), normalize("go"));
        assert!(normalize(" ... ").is_empty());
    }
}
