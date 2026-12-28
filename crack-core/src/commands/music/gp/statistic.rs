//! Guess the Statistic on Discord: the server's opt-in, the start, the rounds
//! and the guesses. The rules and the cards are `crack_gp::gp::StatGame`'s.
//!
//! A game is one task, [`Session`], that posts a round, waits for its timer or
//! for `StatGame::over`, and edits the round into its answer. It never joins
//! voice or claims playback: the voice channel only says who is playing.

use super::playback::gp_voice_players;
use crate::{
    errors::CrackedError,
    messaging::{
        courier,
        messages::{GP_ABORTED, GP_GAME_OVER, GP_SCOREBOARD},
        render::RenderCx,
        transport::{DiscordPress, DiscordTransport, Transport},
    },
    music::PlaybackOwner,
    Context, CrackedResult, Data, Error,
};
use crack_gp::{
    db::stats,
    gp::{
        gp_post, gp_rendered, now, parse_stat_id, user_refs, GpCard, StatCard, StatGame, StatGuess,
        GP_MAX_ROUNDS, GP_MAX_TIMER_SECS, GP_MIN_TIMER_SECS, GP_POINTS_FOOLED_ALL,
        GP_REVEAL_PAUSE_SECS, STAT_DEFAULT_ROUNDS, STAT_DEFAULT_TIMER_SECS, STAT_NOT_ALLOWED,
    },
};
use dashmap::mapref::entry::Entry;
use serenity::all::{
    Cache, ChannelId, ComponentInteraction, ComponentInteractionDataKind,
    Context as SerenityContext, GenericChannelId, GuildId, UserId,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

const IS_ON: &str = "📊 Guess the Statistic is **on** for this server. Its rounds show facts from the queue history about the people in the voice channel, and then name them. `/aa statistic allow:false` turns it off.";
const IS_OFF: &str = "📊 Guess the Statistic is **off** for this server. `/aa statistic allow:true` turns it on: its rounds show facts from the queue history about the people in the voice channel, and then name them.";

/// How long the next round waits for someone it could be about to be in the
/// channel. A dropped connection is usually back well within it.
const REJOIN_GRACE: Duration = Duration::from_secs(30);
/// How often that is checked.
const REJOIN_POLL: Duration = Duration::from_secs(5);

/// `/aa statistic`: change the server's choice if asked to, and say what it is.
/// Turning it off also ends a game that is running.
pub(super) async fn setting(
    data: &Data,
    guild: GuildId,
    by: UserId,
    allow: Option<bool>,
) -> CrackedResult<&'static str> {
    let pool = data
        .database_pool
        .as_ref()
        .ok_or(CrackedError::NoDatabasePool)?;
    if let Some(allow) = allow {
        stats::set_allowed(pool, guild, by, allow).await?;
        if !allow {
            end(data, guild, by, true)?;
        }
    }
    Ok(if stats::allowed(pool, guild).await? {
        IS_ON
    } else {
        IS_OFF
    })
}

/// Can the lobby offer the mode here? Without a database, or when it can't be
/// read, no: `start` could not run it either.
pub(super) async fn is_allowed(data: &Data, guild: GuildId) -> bool {
    let Some(pool) = data.database_pool.as_ref() else {
        return false;
    };
    stats::allowed(pool, guild).await.unwrap_or_else(|e| {
        tracing::warn!("Guess the Statistic: reading {guild}'s setting: {e}");
        false
    })
}

/// `/aa start mode:Guess the Statistic`.
// Live-Discord glue: it needs a poise Context with people in a voice channel.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn start(
    ctx: Context<'_>,
    guild: GuildId,
    voice: ChannelId,
    rounds: Option<u32>,
    timer: Option<u32>,
) -> Result<(), Error> {
    let data = ctx.data();
    let pool = data
        .database_pool
        .as_ref()
        .ok_or(CrackedError::NoDatabasePool)?;
    if !stats::allowed(pool, guild).await? {
        courier::reply_as(ctx, GpCard::Line(STAT_NOT_ALLOWED.into()).into(), true).await?;
        return Ok(());
    }
    ctx.defer_ephemeral().await?;
    let serenity_ctx = ctx.serenity_context();
    let ids = gp_voice_players(&serenity_ctx.cache, guild, voice);
    let members = stats::member_stats(pool, guild, &ids).await?;
    let mut players = Vec::with_capacity(members.len());
    for id in ids.into_iter().filter(|id| members.contains_key(id)) {
        // From the cache, or Discord when it is not there.
        let name = match guild.member(serenity_ctx, id).await {
            Ok(member) => member.display_name().to_string(),
            Err(e) => {
                tracing::warn!("Guess the Statistic: no name for {id} in {guild}: {e}");
                continue;
            },
        };
        players.push((id, name));
    }
    let rounds = rounds
        .unwrap_or(STAT_DEFAULT_ROUNDS)
        .clamp(1, GP_MAX_ROUNDS) as usize;
    let timer = Duration::from_secs(
        timer
            .map_or(STAT_DEFAULT_TIMER_SECS, u64::from)
            .clamp(GP_MIN_TIMER_SECS, GP_MAX_TIMER_SECS),
    );
    let game = match StatGame::new(
        ctx.id(),
        ctx.author().id,
        voice,
        ctx.channel_id(),
        players,
        members,
        rounds,
    ) {
        Ok(game) => game,
        Err(e) => {
            courier::reply_as(ctx, GpCard::Line(e.to_string()).into(), true).await?;
            return Ok(());
        },
    };
    let total = game.total();
    let session = Session::claim(
        data.clone(),
        Arc::new(DiscordTransport::of(serenity_ctx)),
        Some(serenity_ctx.cache.clone()),
        guild,
        game,
        timer,
    )?;
    tokio::spawn(session.run());
    let capped = if total < rounds {
        format!(" You asked for {rounds}, but there is only enough history for {total}.")
    } else {
        String::new()
    };
    let unit = if total == 1 { "round" } else { "rounds" };
    courier::reply_as(
        ctx,
        GpCard::Line(format!(
            "📊 Guess the Statistic: {total} {unit}, {} seconds each.{capped}",
            timer.as_secs()
        ))
        .into(),
        true,
    )
    .await?;
    Ok(())
}

/// `/aa close`. `false` when no Guess the Statistic game is running.
pub(super) fn close(data: &Data, guild: GuildId, caller: UserId) -> CrackedResult<bool> {
    match data.gp_stat_games.get(&guild) {
        Some(game) => game.close(caller).map(|()| true),
        None => Ok(false),
    }
}

/// `/aa end`. `false` when no Guess the Statistic game is running.
pub(super) fn end(
    data: &Data,
    guild: GuildId,
    caller: UserId,
    is_admin: bool,
) -> CrackedResult<bool> {
    match data.gp_stat_games.get(&guild) {
        Some(game) => game.end(caller, is_admin).map(|()| true),
        None => Ok(false),
    }
}

/// `/aa status`, for someone in the game's channel. `None` when no Guess the
/// Statistic game is running.
pub(super) fn status(
    data: &Data,
    guild: GuildId,
    voice: Option<ChannelId>,
) -> CrackedResult<Option<GpCard>> {
    let Some(game) = data.gp_stat_games.get(&guild) else {
        return Ok(None);
    };
    if voice != Some(game.voice) {
        return Err(CrackedError::NotInGameVoiceChannel);
    }
    Ok(Some(GpCard::Statistic(game.status(now()))))
}

/// A running game: its entry in `gp_stat_games`, removed when this is dropped,
/// so a panic cannot leave a guild with a game nobody can end.
struct Session {
    data: Arc<Data>,
    transport: Arc<dyn Transport>,
    /// `None` only in tests: then `players` is who is in the channel.
    cache: Option<Arc<Cache>>,
    guild: GuildId,
    id: u64,
    voice: ChannelId,
    text: GenericChannelId,
    players: Vec<UserId>,
    total: usize,
    timer: Duration,
    over: watch::Receiver<usize>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.data
            .gp_stat_games
            .remove_if(&self.guild, |_, game| game.id == self.id);
    }
}

impl Session {
    /// Put `game` in the map, unless the guild already has a game.
    fn claim(
        data: Arc<Data>,
        transport: Arc<dyn Transport>,
        cache: Option<Arc<Cache>>,
        guild: GuildId,
        game: StatGame,
        timer: Duration,
    ) -> CrackedResult<Self> {
        if data.gp_is_active(guild) {
            return Err(CrackedError::GameAlreadyRunning);
        }
        // Finish the Lyrics: this mode leaves playback alone, but it is still a game.
        if data.playback_owner(guild) != PlaybackOwner::Free {
            return Err(CrackedError::GameInProgress);
        }
        let Entry::Vacant(slot) = data.gp_stat_games.entry(guild) else {
            return Err(CrackedError::GameAlreadyRunning);
        };
        let game = slot.insert(game);
        let (id, voice, text) = (game.id, game.voice, game.text);
        let (total, over, players) = (game.total(), game.over(), game.player_ids());
        drop(game);
        Ok(Self {
            data,
            transport,
            cache,
            guild,
            id,
            voice,
            text,
            players,
            total,
            timer,
            over,
        })
    }

    async fn run(mut self) {
        let posted = self.run_rounds().await;
        let scores = self
            .data
            .gp_stat_games
            .get(&self.guild)
            .map(|game| game.sorted_scores())
            .unwrap_or_default();
        let (guild, text, transport) = (self.guild, self.text, self.transport.clone());
        let ended = self.is_ended();
        // Before the last message: whoever reads it can start the next game.
        drop(self);
        let card = match posted {
            Ok(()) => GpCard::Scoreboard {
                scores: user_refs(&scores),
                title: if ended { GP_SCOREBOARD } else { GP_GAME_OVER },
                lead: None,
            },
            Err(e) => {
                tracing::warn!("Guess the Statistic: posting a round in {guild}: {e:?}");
                GpCard::Line(GP_ABORTED.into())
            },
        };
        gp_post(&*transport, text, card).await;
    }

    async fn run_rounds(&mut self) -> Result<(), Error> {
        for number in 1..=self.total {
            // Everyone there was still something to ask about has left for good.
            let Some(card) = self.open_round(number).await else {
                return Ok(());
            };
            let message = courier::post_message(
                &*self.transport,
                self.text,
                &gp_rendered(GpCard::Statistic(card)),
            )
            .await?;
            self.wait(number, self.timer).await;
            let ended = self.is_ended();
            let result = self
                .data
                .gp_stat_games
                .get_mut(&self.guild)
                .and_then(|mut game| if ended { None } else { game.finish_round() });
            let card = match result {
                Some(result) => StatCard::result(result, now()),
                None => StatCard::Cancelled {
                    number,
                    total: self.total,
                },
            };
            let out = gp_rendered(GpCard::Statistic(card));
            if let Err(e) =
                courier::edit_rendered_message(&*self.transport, self.text, message, out.clone())
                    .await
            {
                // Deleted, most likely. The answer is still owed to the room.
                tracing::warn!(
                    "Guess the Statistic: editing a round in {}: {e:?}",
                    self.guild
                );
                courier::post_message(&*self.transport, self.text, &out).await?;
            }
            if ended {
                return Ok(());
            }
            self.wait(usize::MAX, Duration::from_secs(GP_REVEAL_PAUSE_SECS))
                .await;
            if self.is_ended() {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Open round `number`, waiting up to [`REJOIN_GRACE`] while nobody it could
    /// be about is in the channel. `None` when they stay away or the game ends.
    async fn open_round(&mut self, number: usize) -> Option<StatCard> {
        let mut waited = Duration::ZERO;
        loop {
            let present = self.present();
            let closes_at = now().saturating_add_unsigned(self.timer.as_secs());
            let opened = self
                .data
                .gp_stat_games
                .get_mut(&self.guild)
                .and_then(|mut game| {
                    game.open_round(number, &present, now(), closes_at, &mut rand::rng())
                });
            if opened.is_some() || waited >= REJOIN_GRACE {
                return opened;
            }
            self.wait(usize::MAX, REJOIN_POLL).await;
            if self.is_ended() {
                return None;
            }
            waited += REJOIN_POLL;
        }
    }

    /// Sleep for `time`, or until round `number` is over.
    async fn wait(&mut self, number: usize, time: Duration) {
        let _ = tokio::time::timeout(time, self.over.wait_for(|over| *over >= number)).await;
    }

    fn is_ended(&self) -> bool {
        *self.over.borrow() == usize::MAX
    }

    fn present(&self) -> Vec<UserId> {
        match &self.cache {
            Some(cache) => gp_voice_players(cache, self.guild, self.voice),
            None => self.players.clone(),
        }
    }
}

/// Answer a pick from a round's dropdown, to the picker alone.
// Live-Discord glue: it needs a component interaction. What it decides is
// `StatGame::guess`'s, and tested there.
#[cfg_attr(test, mutants::skip)]
pub(crate) async fn handle_stat_component(
    data: &Data,
    ctx: &SerenityContext,
    mci: &ComponentInteraction,
) -> Result<(), Error> {
    let text = match stat_guess(data, ctx, mci) {
        Ok(guess) => guess_text(guess),
        Err(e) => e.to_string(),
    };
    let press = DiscordPress {
        http: &ctx.http,
        interaction: mci,
    };
    courier::respond(&press, &GpCard::Line(text).into(), &RenderCx::now(), true).await?;
    Ok(())
}

fn stat_guess(
    data: &Data,
    ctx: &SerenityContext,
    mci: &ComponentInteraction,
) -> CrackedResult<StatGuess> {
    // A game from before a restart, or one that has ended.
    let gone = CrackedError::Other("📊 That game is over.");
    let (Some(guild), Some((id, number))) = (mci.guild_id, parse_stat_id(&mci.data.custom_id))
    else {
        return Err(gone);
    };
    let ComponentInteractionDataKind::StringSelect { values } = &mci.data.kind else {
        return Err(gone);
    };
    let Some(guessed) = values
        .first()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v != 0)
    else {
        return Err(gone);
    };
    // Read the cache before taking the game's lock.
    let voice = guild
        .to_guild_cached(&ctx.cache)
        .and_then(|g| g.voice_states.get(&mci.user.id).and_then(|v| v.channel_id));
    let present = voice.map_or_else(Vec::new, |vc| gp_voice_players(&ctx.cache, guild, vc));
    let mut game = data
        .gp_stat_games
        .get_mut(&guild)
        .filter(|game| game.id == id)
        .ok_or(gone)?;
    game.guess(number, mci.user.id, voice, UserId::new(guessed), &present)
}

fn guess_text(guess: StatGuess) -> String {
    match guess {
        StatGuess::Recorded => {
            "🤫 Guess locked in. You can change it until the round closes.".into()
        },
        StatGuess::Changed => "🔁 Guess changed.".into(),
        StatGuess::AboutYou => format!(
            "🙈 This one is about you! Keep a straight face: you get {GP_POINTS_FOOLED_ALL} points if they guess and nobody gets it."
        ),
        StatGuess::NotYou => "📊 It isn't you. Pick someone else.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_glue::{data, game_with, A, B, G, TC};
    use super::*;
    use crate::messaging::test_support::{FakeTransport, Op};
    use crate::messaging::transport::TransportError;
    use crack_gp::db::stats::MemberStats;
    use std::collections::HashMap;

    const C: UserId = UserId::new(9_003);
    const VC: ChannelId = ChannelId::new(10);

    /// Two facts, both about B.
    fn stat_game(id: u64) -> StatGame {
        let songs = |songs, skips| MemberStats {
            songs,
            skips,
            ..MemberStats::default()
        };
        let members: HashMap<_, _> = [(A, songs(1, 0)), (B, songs(9, 9)), (C, songs(2, 0))].into();
        let players = vec![(A, "a".into()), (B, "b".into()), (C, "c".into())];
        StatGame::new(id, A, VC, TC, players, members, 5).unwrap()
    }

    fn session(data: &Data, fake: &Arc<FakeTransport>, id: u64) -> CrackedResult<Session> {
        Session::claim(
            Arc::new(data.clone()),
            fake.clone(),
            None,
            G,
            stat_game(id),
            Duration::from_secs(45),
        )
    }

    fn guess(data: &Data, number: usize, who: UserId, whom: UserId) -> CrackedResult<StatGuess> {
        data.gp_stat_games
            .get_mut(&G)
            .unwrap()
            .guess(number, who, Some(VC), whom, &[A, B, C])
    }

    fn body(fake: &FakeTransport, i: usize) -> String {
        format!("{:?}", fake.sent.lock().unwrap()[i])
    }

    #[tokio::test(start_paused = true)]
    async fn a_game_posts_each_round_answers_it_in_place_and_ends_with_the_scores() {
        let data = data();
        let fake = Arc::new(FakeTransport::default());
        let run = tokio::spawn(session(&data, &fake, 1).unwrap().run());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.ops(), [Op::Send(TC.get())]);
        assert!(!body(&fake, 0).contains("<@"), "{}", body(&fake, 0));
        guess(&data, 1, A, B).unwrap();
        assert_eq!(fake.ops().len(), 1, "C has not guessed");
        guess(&data, 1, C, A).unwrap();
        // Everyone is in, so the answer does not wait for the timer.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.ops()[1..], [Op::Edit(TC.get(), 1000)]);
        run.await.unwrap();
        assert_eq!(
            fake.ops()[2..],
            [
                Op::Send(TC.get()),
                Op::Edit(TC.get(), 1001),
                Op::Send(TC.get())
            ]
        );
        // `sent` holds the edits too, in order.
        assert!(body(&fake, 1).contains("It was <@"), "{}", body(&fake, 1));
        assert!(body(&fake, 4).contains(GP_GAME_OVER), "{}", body(&fake, 4));
        assert!(data.gp_stat_games.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_host_closes_a_round_and_ends_the_game() {
        let data = data();
        let fake = Arc::new(FakeTransport::default());
        let run = tokio::spawn(session(&data, &fake, 1).unwrap().run());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(close(&data, G, B).is_err());
        assert!(close(&data, G, A).unwrap());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.ops().len(), 2, "answered");
        tokio::time::sleep(Duration::from_secs(GP_REVEAL_PAUSE_SECS)).await;
        assert_eq!(fake.ops().len(), 3, "the next round is not closed with it");
        assert!(end(&data, G, B, false).is_err());
        assert!(end(&data, G, A, false).unwrap());
        run.await.unwrap();
        assert_eq!(
            fake.ops()[3..],
            [Op::Edit(TC.get(), 1001), Op::Send(TC.get())]
        );
        assert!(!body(&fake, 3).contains("<@"), "{}", body(&fake, 3));
        assert!(body(&fake, 4).contains(GP_SCOREBOARD));
        assert!(!close(&data, G, A).unwrap(), "no game is left");
        assert!(!end(&data, G, A, false).unwrap());
        assert!(status(&data, G, Some(VC)).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_round_that_cannot_be_posted_ends_the_game_and_says_so() {
        let data = data();
        let fake = Arc::new(FakeTransport::default());
        fake.send_failures
            .lock()
            .unwrap()
            .push_back(TransportError::Other("503".into()));
        session(&data, &fake, 1).unwrap().run().await;
        assert_eq!(fake.texts().last().unwrap(), GP_ABORTED);
        assert!(data.gp_stat_games.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_round_waits_for_someone_to_come_back_but_not_forever() {
        let data = data();
        let fake = Arc::new(FakeTransport::default());
        // Both facts are about B, who is away.
        let mut away = session(&data, &fake, 1).unwrap();
        away.players = vec![A, C];
        let started = tokio::time::Instant::now();
        assert!(away.open_round(1).await.is_none());
        assert_eq!(started.elapsed(), REJOIN_GRACE);
        away.players.push(B);
        assert!(away.open_round(1).await.is_some(), "B is back");
        drop(away);

        let mut away = session(&data, &fake, 2).unwrap();
        away.players = vec![A, C];
        let run = tokio::spawn(away.run());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(end(&data, G, A, false).unwrap());
        let ending = tokio::time::Instant::now();
        run.await.unwrap();
        assert_eq!(ending.elapsed(), Duration::ZERO, "`/aa end` cuts it short");
        assert_eq!(fake.ops(), [Op::Send(TC.get())], "only the scoreboard");
    }

    #[tokio::test]
    async fn it_does_not_start_over_finish_the_lyrics() {
        let data = data();
        let fake = Arc::new(FakeTransport::default());
        data.claim_playback(G, PlaybackOwner::FinishLyrics).unwrap();
        assert!(matches!(
            session(&data, &fake, 1),
            Err(CrackedError::GameInProgress)
        ));
        assert!(data.gp_stat_games.is_empty());
        data.release_playback(G);
        assert!(session(&data, &fake, 1).is_ok());
    }

    #[tokio::test]
    async fn a_guild_has_one_game_at_a_time() {
        let data = data();
        let fake = Arc::new(FakeTransport::default());
        let first = session(&data, &fake, 1).unwrap();
        assert!(matches!(
            session(&data, &fake, 2),
            Err(CrackedError::GameAlreadyRunning)
        ));
        assert!(
            data.gp_stat_games.contains_key(&G),
            "the first is untouched"
        );
        assert!(status(&data, G, None).is_err(), "not in the channel");
        assert!(status(&data, G, Some(VC)).unwrap().is_some());
        drop(first);
        assert!(data.gp_stat_games.is_empty());
        game_with(&data, &["prompt"]);
        assert!(matches!(
            session(&data, &fake, 3),
            Err(CrackedError::GameAlreadyRunning)
        ));
    }

    #[test]
    fn a_player_hears_when_it_is_about_them() {
        assert!(guess_text(StatGuess::AboutYou).contains("100 points"));
    }

    pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./test_migrations");

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn the_setting_is_off_until_changed_and_off_ends_a_game(pool: sqlx::PgPool) {
        let data = Data(Arc::new(crate::DataInner {
            database_pool: Some(pool),
            ..crate::DataInner::default()
        }));
        assert_eq!(setting(&data, G, A, None).await.unwrap(), IS_OFF);
        assert!(!is_allowed(&data, G).await);
        assert_eq!(setting(&data, G, A, Some(true)).await.unwrap(), IS_ON);
        assert!(is_allowed(&data, G).await);
        assert_eq!(setting(&data, G, B, None).await.unwrap(), IS_ON);
        let fake = Arc::new(FakeTransport::default());
        let game = session(&data, &fake, 1).unwrap();
        assert_eq!(setting(&data, G, B, Some(false)).await.unwrap(), IS_OFF);
        assert!(game.is_ended());
    }

    #[tokio::test]
    async fn the_setting_needs_a_database() {
        assert!(matches!(
            setting(&data(), G, A, None).await,
            Err(CrackedError::NoDatabasePool)
        ));
        assert!(!is_allowed(&data(), G).await);
    }
}
