//! Guess the Statistic, a mode of Aux Anonymous with no songs to send: each
//! round shows a fact from the server's queue history, and the players guess
//! which of them it is about.
//!
//! Here are the facts that can be asked ([`statistics`]), the game's state and
//! its cards. The history comes from [`crate::db::stats`]; the rounds are timed
//! and posted by crack-core. A game lives in memory only, and never touches
//! playback, so music keeps playing under it.

use super::state::{GP_MAX_PLAYERS, GP_POINTS_CORRECT, GP_POINTS_FOOLED_ALL};
use super::ui::{field, mention, scores_lines, song_name, user_refs};
use crate::db::stats::MemberStats;
use ::serenity::all::{ChannelId, GenericChannelId, UserId};
use crack_common::{
    errors::CrackedError,
    format::{clip, DESCRIPTION_MAX, FIELD_MAX},
    messages::{GP_FOOLED_EVERYONE, GP_GUESSED_RIGHT, GP_NOBODY_GUESSED, GP_SCOREBOARD},
    render::Rendered,
    CrackedResult,
};
use crack_model::{colour, Card, Row, Select, SelectOption};
use crack_types::discord::ToRef;
use rand::{
    seq::{IndexedRandom, SliceRandom},
    Rng,
};
use std::{
    collections::{HashMap, HashSet},
    mem::{discriminant, Discriminant},
};
use tokio::sync::watch;

/// Custom ids look like `gpstat:<game id>:<round number>`.
pub const STAT_CUSTOM_ID_PREFIX: &str = "gpstat:";
pub const STAT_DEFAULT_ROUNDS: u32 = 5;
pub const STAT_DEFAULT_TIMER_SECS: u64 = 45;
/// With two players, whoever it is not about always knows the answer.
pub const STAT_MIN_PLAYERS: usize = 3;

/// The least a count has to be to make a question: "most skips: 1" is not one.
const MIN_COUNT: i64 = 3;
/// The least songs someone has queued before their first one is worth asking.
const MIN_SONGS: i64 = 5;
/// The least time queued, in seconds, for "the most music".
const MIN_SECONDS: i64 = 600;

const DAY_SECS: i64 = 86_400;
const HOUR_SECS: i64 = 3_600;

// ------------------------------------------------------------------
// The facts
// ------------------------------------------------------------------

/// A fact about one player, true of no other player in the game.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatFact {
    MostSongs(i64),
    MostTime {
        seconds: i64,
    },
    MostArtists(i64),
    MostRepeats {
        song: String,
        times: i64,
    },
    LongestStreak {
        days: i64,
    },
    MostSkips(i64),
    MostShuffles(i64),
    MostClears(i64),
    MostPauses(i64),
    TopArtist {
        artist: String,
        songs: i64,
    },
    /// 0 to 23, UTC.
    TopHour(i32),
    FirstSong(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statistic {
    pub subject: UserId,
    pub fact: StatFact,
}

impl StatFact {
    /// The question, as Discord markdown. `now` dates the hour, so that each
    /// reader sees it in their own time zone.
    fn question(&self, now: i64) -> String {
        match self {
            Self::MostSongs(n) => format!("Who has queued the most songs? **{n}** of them."),
            Self::MostTime { seconds } => {
                let length = if *seconds >= 2 * HOUR_SECS {
                    format!("{} hours", seconds / HOUR_SECS)
                } else {
                    format!("{} minutes", seconds / 60)
                };
                format!("Who has queued the most music? **{length}** of it.")
            },
            Self::MostArtists(n) => {
                format!("Who has queued the most different artists? **{n}** of them.")
            },
            Self::MostRepeats { song, times } => format!(
                "Who has queued one song more than anyone has queued any other? **{}**, {times} times.",
                song_name(song)
            ),
            Self::LongestStreak { days } => {
                format!("Who has queued songs the most days in a row? **{days}** days.")
            },
            Self::MostSkips(n) => format!("Who skips the most? **{n}** skips."),
            Self::MostShuffles(n) => format!("Who shuffles the queue the most? **{n}** times."),
            Self::MostClears(n) => format!("Who clears the queue the most? **{n}** times."),
            Self::MostPauses(n) => format!("Who pauses the most? **{n}** times."),
            Self::TopArtist { artist, songs } => format!(
                "Whose most queued artist is **{}**? {songs} songs.",
                song_name(artist)
            ),
            Self::TopHour(hour) => {
                let start = now - now.rem_euclid(DAY_SECS) + i64::from(*hour) * HOUR_SECS;
                format!(
                    "Whose busiest hour for queueing songs is <t:{start}:t> to <t:{}:t>?",
                    start + HOUR_SECS
                )
            },
            Self::FirstSong(song) => {
                format!("Whose first song here was **{}**?", song_name(song))
            },
        }
    }
}

/// Every fact there is to ask about `members`. A "most" is asked only when one
/// player leads outright, and a favourite only when no other player shares it,
/// so each question has one right answer.
pub fn statistics(members: &HashMap<UserId, MemberStats>) -> Vec<Statistic> {
    let mut out = Vec::new();
    let mut most =
        |count: fn(&MemberStats) -> i64, least: i64, fact: fn(&MemberStats) -> StatFact| {
            let Some(top) = members.values().map(count).max().filter(|n| *n >= least) else {
                return;
            };
            let mut leaders = members.iter().filter(|(_, s)| count(s) == top);
            if let (Some((subject, stats)), None) = (leaders.next(), leaders.next()) {
                out.push(Statistic {
                    subject: *subject,
                    fact: fact(stats),
                });
            }
        };
    most(|s| s.songs, MIN_COUNT, |s| StatFact::MostSongs(s.songs));
    most(
        |s| s.seconds,
        MIN_SECONDS,
        |s| StatFact::MostTime { seconds: s.seconds },
    );
    most(
        |s| s.artists,
        MIN_COUNT,
        |s| StatFact::MostArtists(s.artists),
    );
    most(
        |s| s.top_song.as_ref().map_or(0, |c| c.times),
        MIN_COUNT,
        |s| StatFact::MostRepeats {
            song: s
                .top_song
                .as_ref()
                .map_or_else(String::new, |c| c.name.clone()),
            times: s.top_song.as_ref().map_or(0, |c| c.times),
        },
    );
    most(
        |s| s.streak_days,
        MIN_COUNT,
        |s| StatFact::LongestStreak {
            days: s.streak_days,
        },
    );
    most(|s| s.skips, MIN_COUNT, |s| StatFact::MostSkips(s.skips));
    most(
        |s| s.shuffles,
        MIN_COUNT,
        |s| StatFact::MostShuffles(s.shuffles),
    );
    most(|s| s.clears, MIN_COUNT, |s| StatFact::MostClears(s.clears));
    most(|s| s.pauses, MIN_COUNT, |s| StatFact::MostPauses(s.pauses));

    // Shared with anyone, however little they queued, is shared.
    let artist = |s: &MemberStats| s.top_artist.as_ref().map(|c| c.name.to_lowercase());
    let hour = |s: &MemberStats| s.top_hour.map(|(hour, _)| hour);
    let first = |s: &MemberStats| s.first_song.as_ref().map(|t| t.to_lowercase());
    for (subject, stats) in members {
        let others = || {
            members
                .iter()
                .filter(|(id, _)| *id != subject)
                .map(|(_, s)| s)
        };
        let mut favourite = |fact| {
            out.push(Statistic {
                subject: *subject,
                fact,
            });
        };
        if let Some(top) = stats.top_artist.as_ref().filter(|c| c.times >= MIN_COUNT) {
            if others().all(|s| artist(s) != artist(stats)) {
                favourite(StatFact::TopArtist {
                    artist: top.name.clone(),
                    songs: top.times,
                });
            }
        }
        if let Some((top, _)) = stats.top_hour.filter(|(_, songs)| *songs >= MIN_COUNT) {
            if others().all(|s| hour(s) != Some(top)) {
                favourite(StatFact::TopHour(top));
            }
        }
        if let Some(song) = stats
            .first_song
            .as_ref()
            .filter(|_| stats.songs >= MIN_SONGS)
        {
            if others().all(|s| first(s) != first(stats)) {
                favourite(StatFact::FirstSong(song.clone()));
            }
        }
    }
    out
}

// ------------------------------------------------------------------
// The game
// ------------------------------------------------------------------

/// What came of a guess. The guesser is told only this, so nobody learns before
/// the answer that a fact is about them, or is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatGuess {
    Recorded,
    Changed,
}

#[derive(Clone, Debug)]
struct StatRound {
    number: usize,
    statistic: Statistic,
    closes_at: i64,
    /// guesser -> guessed. Last guess wins.
    guesses: HashMap<UserId, UserId>,
}

/// A round as it ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatResult {
    pub number: usize,
    pub total: usize,
    pub statistic: Statistic,
    pub correct: Vec<UserId>,
    pub fooled_everyone: bool,
    pub scores: Vec<(UserId, u32)>,
}

#[derive(Debug)]
pub struct StatGame {
    pub id: u64,
    pub host: UserId,
    pub voice: ChannelId,
    pub text: GenericChannelId,
    /// Who a fact can be about, with their display names: the dropdown.
    players: Vec<(UserId, String)>,
    /// The facts not asked yet.
    facts: Vec<Statistic>,
    asked: Vec<Discriminant<StatFact>>,
    total: usize,
    round: Option<StatRound>,
    scores: HashMap<UserId, u32>,
    /// Rounds up to this number are over; `usize::MAX` once the game is.
    over: watch::Sender<usize>,
}

impl StatGame {
    /// A game of at most `rounds` rounds over `members`' history, or why there
    /// cannot be one. `players` are the people in the voice channel; those with
    /// no history here can guess, but are not in the dropdown.
    pub fn new(
        id: u64,
        host: UserId,
        voice: ChannelId,
        text: GenericChannelId,
        mut players: Vec<(UserId, String)>,
        mut members: HashMap<UserId, MemberStats>,
        rounds: usize,
    ) -> CrackedResult<Self> {
        players.retain(|(id, _)| members.contains_key(id));
        // Discord's menu holds 25. The ones with the most to ask about stay.
        players.sort_by_key(|(id, _)| std::cmp::Reverse(members[id].songs));
        players.truncate(GP_MAX_PLAYERS);
        if players.len() < STAT_MIN_PLAYERS {
            return Err(CrackedError::Other(
                "📊 Guess the Statistic needs at least three people in your voice channel who have queued songs on this server.",
            ));
        }
        let listed: HashSet<UserId> = players.iter().map(|(id, _)| *id).collect();
        members.retain(|id, _| listed.contains(id));
        let facts = statistics(&members);
        if facts.is_empty() {
            return Err(CrackedError::Other(
                "📊 There isn't enough queue history yet for the people in your voice channel. Queue some more songs first.",
            ));
        }
        // By name, so the order says nothing about who has queued the most.
        players.sort_by_key(|(_, name)| name.to_lowercase());
        Ok(Self {
            id,
            host,
            voice,
            text,
            total: rounds.min(facts.len()),
            players,
            facts,
            asked: Vec::new(),
            round: None,
            scores: HashMap::new(),
            over: watch::channel(0).0,
        })
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn player_ids(&self) -> Vec<UserId> {
        self.players.iter().map(|(id, _)| *id).collect()
    }

    /// Told when a round or the game is over: see [`StatGame::end`].
    pub fn over(&self) -> watch::Receiver<usize> {
        self.over.subscribe()
    }

    /// Open round `number` on a fact about someone in `present`, or `None` when
    /// nobody there has one left. The facts about whoever is away are kept: they
    /// may only have lost their connection.
    ///
    /// The subject is drawn afresh each round from everyone with a fact left,
    /// and then the fact. Drawing from the facts alone would make most rounds
    /// about whoever leads the most counts, and taking turns would give away
    /// the last rounds by elimination.
    pub fn open_round(
        &mut self,
        number: usize,
        present: &[UserId],
        now: i64,
        closes_at: i64,
        rng: &mut impl Rng,
    ) -> Option<StatCard> {
        let mut subjects: Vec<UserId> = self
            .facts
            .iter()
            .map(|s| s.subject)
            .filter(|subject| present.contains(subject))
            .collect();
        subjects.sort_unstable();
        subjects.dedup();
        let subject = *subjects.choose(rng)?;
        let mut theirs: Vec<usize> = (0..self.facts.len())
            .filter(|i| self.facts[*i].subject == subject)
            .collect();
        theirs.shuffle(rng);
        // A kind of question the game has asked least, for variety.
        let kind = |i: &usize| discriminant(&self.facts[*i].fact);
        let pick = theirs
            .into_iter()
            .min_by_key(|i| self.asked.iter().filter(|k| **k == kind(i)).count())?;
        let statistic = self.facts.swap_remove(pick);
        self.asked.push(discriminant(&statistic.fact));
        let card = StatCard::Open {
            id: format!("{STAT_CUSTOM_ID_PREFIX}{}:{number}", self.id),
            number,
            total: self.total,
            question: statistic.fact.question(now),
            closes_at,
            players: self.players.clone(),
        };
        self.round = Some(StatRound {
            number,
            statistic,
            closes_at,
            guesses: HashMap::new(),
        });
        Some(card)
    }

    /// Record a guess from someone in `voice`, who may pick themselves. When
    /// everyone in `present` has guessed, the round is over. That includes who
    /// it is about: not waiting for them would give them away.
    pub fn guess(
        &mut self,
        number: usize,
        guesser: UserId,
        voice: Option<ChannelId>,
        guessed: UserId,
        present: &[UserId],
    ) -> CrackedResult<StatGuess> {
        let round = self
            .round
            .as_mut()
            .filter(|r| r.number == number && *self.over.borrow() < number)
            .ok_or(CrackedError::Other(STAT_ROUND_OVER))?;
        if voice != Some(self.voice) {
            return Err(CrackedError::NotInGameVoiceChannel);
        }
        if !self.players.iter().any(|(id, _)| *id == guessed) {
            return Err(CrackedError::Other(STAT_ROUND_OVER));
        }
        let changed = round.guesses.insert(guesser, guessed).is_some();
        // On the board from the first guess, right or wrong.
        self.scores.entry(guesser).or_default();
        // An empty list is a cache miss, not an empty room: the guesser is in it.
        let everyone_in =
            !present.is_empty() && present.iter().all(|p| round.guesses.contains_key(p));
        if everyone_in {
            self.over.send_replace(number);
        }
        Ok(if changed {
            StatGuess::Changed
        } else {
            StatGuess::Recorded
        })
    }

    /// End the open round's guessing now. The host's `/aa close`.
    pub fn close(&self, caller: UserId) -> CrackedResult<()> {
        if caller != self.host {
            return Err(CrackedError::NotGameHost);
        }
        let round = self
            .round
            .as_ref()
            .ok_or(CrackedError::Other(STAT_ROUND_OVER))?;
        self.over.send_replace(round.number);
        Ok(())
    }

    /// End the game now: the host's, or a server manager's, `/aa end`.
    pub fn end(&self, caller: UserId, is_admin: bool) -> CrackedResult<()> {
        if caller != self.host && !is_admin {
            return Err(CrackedError::NotGameHost);
        }
        self.over.send_replace(usize::MAX);
        Ok(())
    }

    /// Take the open round and score it.
    pub fn finish_round(&mut self) -> Option<StatResult> {
        let round = self.round.take()?;
        let subject = round.statistic.subject;
        let mut correct: Vec<UserId> = round
            .guesses
            .iter()
            .filter(|(_, guessed)| **guessed == subject)
            .map(|(guesser, _)| *guesser)
            .collect();
        correct.sort_unstable();
        for guesser in &correct {
            *self.scores.entry(*guesser).or_default() += GP_POINTS_CORRECT;
        }
        // Of the others: the subject's own guess, right or wrong, fools nobody.
        // Nobody trying is not the same as nobody getting it.
        let mut others = round.guesses.iter().filter(|(id, _)| **id != subject);
        let fooled_everyone =
            others.clone().next().is_some() && others.all(|(_, guessed)| *guessed != subject);
        if fooled_everyone {
            *self.scores.entry(subject).or_default() += GP_POINTS_FOOLED_ALL;
        }
        Some(StatResult {
            number: round.number,
            total: self.total,
            statistic: round.statistic,
            correct,
            fooled_everyone,
            scores: self.sorted_scores(),
        })
    }

    /// Highest first.
    pub fn sorted_scores(&self) -> Vec<(UserId, u32)> {
        let mut scores: Vec<_> = self.scores.iter().map(|(id, n)| (*id, *n)).collect();
        scores.sort_unstable_by_key(|(id, n)| (std::cmp::Reverse(*n), *id));
        scores
    }

    /// `/aa status`. It counts the guesses and does not say who made them.
    pub fn status(&self, now: i64) -> StatCard {
        StatCard::Status {
            round: self
                .round
                .as_ref()
                .map(|r| (r.number, r.statistic.fact.question(now), r.closes_at)),
            total: self.total,
            guesses: self.round.as_ref().map_or(0, |r| r.guesses.len()),
            scores: self.sorted_scores(),
        }
    }
}

/// Shown wherever the mode is asked for on a server that has it off.
pub const STAT_NOT_ALLOWED: &str = "📊 Guess the Statistic is off on this server, because it shows who queued what. Someone who can manage the server can turn it on with `/aa statistic allow:true`.";
const STAT_ROUND_OVER: &str = "📊 That round is over.";

/// The game id and round number in a dropdown's custom id.
pub fn parse_stat_id(custom_id: &str) -> Option<(u64, usize)> {
    let (game, round) = custom_id
        .strip_prefix(STAT_CUSTOM_ID_PREFIX)?
        .split_once(':')?;
    Some((game.parse().ok()?, round.parse().ok()?))
}

// ------------------------------------------------------------------
// The cards
// ------------------------------------------------------------------

/// What Guess the Statistic posts. Only [`StatCard::Result`] says who a fact
/// is about.
#[derive(Debug, Clone)]
pub enum StatCard {
    Open {
        id: String,
        number: usize,
        total: usize,
        question: String,
        closes_at: i64,
        players: Vec<(UserId, String)>,
    },
    Result {
        question: String,
        result: StatResult,
    },
    /// The game ended with this round open: its answer stays unsaid.
    Cancelled { number: usize, total: usize },
    Status {
        /// Number, question and closing time; `None` between rounds.
        round: Option<(usize, String, i64)>,
        total: usize,
        guesses: usize,
        scores: Vec<(UserId, u32)>,
    },
}

impl StatCard {
    pub fn result(result: StatResult, now: i64) -> Self {
        Self::Result {
            question: result.statistic.fact.question(now),
            result,
        }
    }

    pub(in crate::gp) fn render(&self) -> Rendered {
        let title = |number: &usize, total: &usize| {
            Some(format!("📊 Guess the Statistic · Round {number}/{total}"))
        };
        match self {
            Self::Open {
                id,
                number,
                total,
                question,
                closes_at,
                players,
            } => Rendered::card(Card {
                title: title(number, total),
                description: Some(clip(
                    &format!(
                        "{question}\n\nPick who you think it is, even if that is you. You can change your guess until the round closes <t:{closes_at}:R>, or as soon as everyone has guessed."
                    ),
                    DESCRIPTION_MAX,
                )),
                colour: Some(colour::BLURPLE),
                ..Card::default()
            })
            .with_rows(vec![Row::Select(Select {
                id: id.clone(),
                placeholder: Some("Who is it?".into()),
                options: players
                    .iter()
                    .map(|(id, name)| SelectOption {
                        label: name.clone(),
                        value: id.to_string(),
                        default: false,
                    })
                    .collect(),
                min: Some(1),
                max: Some(1),
            })]),
            Self::Result { question, result } => {
                let subject = mention(&result.statistic.subject.to_ref());
                let correct = if result.correct.is_empty() {
                    GP_NOBODY_GUESSED.to_string()
                } else {
                    result
                        .correct
                        .iter()
                        .map(|id| mention(&id.to_ref()))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut fields = vec![field(GP_GUESSED_RIGHT, clip(&correct, FIELD_MAX), false)];
                if result.fooled_everyone {
                    fields.push(field(GP_FOOLED_EVERYONE, subject.clone(), false));
                }
                fields.push(scoreboard(&result.scores));
                Rendered::card(Card {
                    title: title(&result.number, &result.total),
                    description: Some(clip(
                        &format!("{question}\n\n🎉 It was {subject}"),
                        DESCRIPTION_MAX,
                    )),
                    fields,
                    colour: Some(colour::DARK_GREEN),
                    ..Card::default()
                })
            },
            Self::Cancelled { number, total } => Rendered::card(Card {
                title: title(number, total),
                description: Some("The game ended before this round did.".into()),
                colour: Some(colour::DARKER_GREY),
                ..Card::default()
            }),
            Self::Status {
                round,
                total,
                guesses,
                scores,
            } => {
                let (title, description) = match round {
                    Some((number, question, closes_at)) => (
                        title(number, total),
                        format!("{question}\n\nGuesses so far: {guesses}. Closes <t:{closes_at}:R>."),
                    ),
                    None => (
                        Some("📊 Guess the Statistic".into()),
                        "The next round is about to start.".into(),
                    ),
                };
                Rendered::card(Card {
                    title,
                    description: Some(clip(&description, DESCRIPTION_MAX)),
                    fields: vec![scoreboard(scores)],
                    colour: Some(colour::BLURPLE),
                    ..Card::default()
                })
            },
        }
    }
}

fn scoreboard(scores: &[(UserId, u32)]) -> crack_model::Field {
    field(
        GP_SCOREBOARD,
        clip(&scores_lines(&user_refs(scores)), FIELD_MAX),
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::stats::Counted;
    use rand::{rngs::StdRng, SeedableRng};

    const A: UserId = UserId::new(1);
    const B: UserId = UserId::new(2);
    const C: UserId = UserId::new(3);
    /// In the channel, with no history here.
    const NEW: UserId = UserId::new(4);
    const VC: ChannelId = ChannelId::new(10);
    const TC: GenericChannelId = GenericChannelId::new(20);

    fn counted(name: &str, times: i64) -> Option<Counted> {
        Some(Counted {
            name: name.into(),
            times,
        })
    }

    fn songs(n: i64) -> MemberStats {
        MemberStats {
            songs: n,
            ..MemberStats::default()
        }
    }

    fn members(list: [MemberStats; 3]) -> HashMap<UserId, MemberStats> {
        [A, B, C].into_iter().zip(list).collect()
    }

    fn game_of(list: [MemberStats; 3], rounds: usize) -> CrackedResult<StatGame> {
        let players = [(A, "alice"), (B, "Bob"), (C, "carol"), (NEW, "dave")]
            .map(|(id, name)| (id, name.to_string()))
            .to_vec();
        StatGame::new(7, A, VC, TC, players, members(list), rounds)
    }

    /// One fact, about B.
    fn about_b() -> StatGame {
        game_of([songs(1), songs(9), songs(2)], 5).unwrap()
    }

    fn open(game: &mut StatGame, number: usize, present: &[UserId]) -> Option<StatCard> {
        game.open_round(number, present, 0, 45, &mut StdRng::seed_from_u64(1))
    }

    #[test]
    fn a_most_needs_one_leader_with_enough_to_count() {
        let facts = |list| statistics(&members(list));
        assert_eq!(
            facts([songs(1), songs(9), songs(2)]),
            [Statistic {
                subject: B,
                fact: StatFact::MostSongs(9)
            }]
        );
        assert_eq!(facts([songs(9), songs(9), songs(2)]), [], "a tie");
        assert_eq!(facts([songs(0), songs(1), songs(2)]), [], "too few");
    }

    #[test]
    fn every_count_has_its_own_question() {
        let leader = MemberStats {
            songs: 100,
            seconds: 7200,
            artists: 40,
            top_artist: counted("Zed", 12),
            top_song: counted("One", 11),
            top_hour: Some((22, 30)),
            streak_days: 6,
            first_song: Some("First".into()),
            skips: 5,
            shuffles: 4,
            clears: 3,
            pauses: 7,
        };
        let got = statistics(&members([leader, songs(1), songs(2)]));
        let mut questions: Vec<String> = got.iter().map(|s| s.fact.question(90_000)).collect();
        questions.sort();
        assert_eq!(
            questions,
            [
                "Who clears the queue the most? **3** times.",
                "Who has queued one song more than anyone has queued any other? **One**, 11 times.",
                "Who has queued songs the most days in a row? **6** days.",
                "Who has queued the most different artists? **40** of them.",
                "Who has queued the most music? **2 hours** of it.",
                "Who has queued the most songs? **100** of them.",
                "Who pauses the most? **7** times.",
                "Who shuffles the queue the most? **4** times.",
                "Who skips the most? **5** skips.",
                "Whose busiest hour for queueing songs is <t:165600:t> to <t:169200:t>?",
                "Whose first song here was **First**?",
                "Whose most queued artist is **Zed**? 12 songs.",
            ]
        );
        assert!(got.iter().all(|s| s.subject == A));
    }

    #[test]
    fn a_favourite_two_players_share_is_not_asked() {
        let fan = |artist: &str, times, hour, first: &str| MemberStats {
            songs: 5,
            top_artist: counted(artist, times),
            top_hour: Some((hour, 3)),
            first_song: Some(first.into()),
            ..MemberStats::default()
        };
        // Bob's one ABBA song is enough to make the answer unsure.
        let got = statistics(&members([
            fan("ABBA", 5, 1, "x"),
            fan("abba", 1, 1, "X"),
            fan("Zed", 3, 2, "y"),
        ]));
        let mut asked: Vec<String> = got.iter().map(|s| format!("{:?}", s.fact)).collect();
        asked.sort();
        assert_eq!(
            asked,
            [
                "FirstSong(\"y\")",
                "TopArtist { artist: \"Zed\", songs: 3 }",
                "TopHour(2)"
            ]
        );
        assert!(got.iter().all(|s| s.subject == C));
    }

    #[test]
    fn titles_are_escaped() {
        let fact = StatFact::FirstSong("**@everyone** [x](y)".into());
        let text = fact.question(0);
        assert!(text.contains("\\*\\*\\@everyone"), "{text}");
        assert!(text.contains("\\[x\\]"), "{text}");
    }

    #[test]
    fn a_game_needs_three_players_with_history_and_something_to_ask() {
        let players = vec![(A, "a".to_string()), (B, "b".into()), (NEW, "n".into())];
        let two = StatGame::new(
            7,
            A,
            VC,
            TC,
            players,
            members([songs(9), songs(1), songs(1)]),
            5,
        );
        assert!(two.unwrap_err().to_string().contains("three people"));
        let thin = game_of([songs(1), songs(1), songs(1)], 5);
        assert!(thin
            .unwrap_err()
            .to_string()
            .contains("enough queue history"));
        assert_eq!(about_b().total(), 1, "capped at the facts there are");
    }

    #[test]
    fn the_open_card_lists_players_by_name_and_never_the_answer() {
        let mut game = about_b();
        let card = open(&mut game, 1, &[A, B, C, NEW]).unwrap();
        let StatCard::Open { id, players, .. } = &card else {
            panic!("{card:?}");
        };
        assert_eq!(parse_stat_id(id), Some((7, 1)));
        let names: Vec<&str> = players.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, ["alice", "Bob", "carol"]);
        let body = format!("{:?}", card.render().cards);
        assert!(body.contains("**9** of them"), "{body}");
        assert!(!body.contains("<@"), "{body}");
        let status = format!("{:?}", game.status(0).render().cards);
        assert!(!status.contains("<@"), "{status}");
        for bad in ["gpstat:7", "gpstat:x:1", "gpstat:7:1:2", "gp:g:1:1:1"] {
            assert_eq!(parse_stat_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn right_guesses_score_and_the_last_guess_wins() {
        let mut game = about_b();
        let all = [A, B, C, NEW];
        open(&mut game, 1, &all).unwrap();
        let mut guess = |who, whom| game.guess(1, who, Some(VC), whom, &all).unwrap();
        assert_eq!(guess(A, C), StatGuess::Recorded);
        assert_eq!(guess(A, B), StatGuess::Changed);
        // Who it is about, and who it is not, hear the same as anyone else.
        assert_eq!(guess(B, B), StatGuess::Recorded);
        assert_eq!(guess(C, C), StatGuess::Recorded);
        let result = game.finish_round().unwrap();
        assert_eq!(result.correct, [A, B]);
        assert!(!result.fooled_everyone);
        assert_eq!(result.scores, [(A, 100), (B, 100), (C, 0)]);
        assert!(game.finish_round().is_none());
        let body = format!("{:?}", StatCard::result(result, 0).render().cards);
        assert!(body.contains("It was <@2>"), "{body}");
    }

    #[test]
    fn fooling_everyone_needs_someone_to_have_guessed() {
        let mut game = about_b();
        open(&mut game, 1, &[A, B, C]).unwrap();
        let idle = game.finish_round().unwrap();
        assert!(!idle.fooled_everyone);
        assert_eq!(idle.scores, []);

        let mut game = about_b();
        open(&mut game, 1, &[A, B, C]).unwrap();
        game.guess(1, A, Some(VC), C, &[A, B, C]).unwrap();
        let fooled = game.finish_round().unwrap();
        assert!(fooled.fooled_everyone);
        assert_eq!(fooled.scores, [(B, 100), (A, 0)]);

        // The subject's own guess neither spoils the bonus nor earns it alone.
        for (own, others_guess, fooled, points) in [
            (B, true, true, 200),
            (A, true, true, 100),
            (B, false, false, 100),
            (A, false, false, 0),
        ] {
            let mut game = about_b();
            open(&mut game, 1, &[A, B, C]).unwrap();
            game.guess(1, B, Some(VC), own, &[A, B, C]).unwrap();
            if others_guess {
                game.guess(1, A, Some(VC), C, &[A, B, C]).unwrap();
            }
            let result = game.finish_round().unwrap();
            assert_eq!(result.fooled_everyone, fooled);
            assert!(result.scores.contains(&(B, points)), "{result:?}");
        }
    }

    #[test]
    fn a_guess_must_come_from_the_channel_in_the_open_round() {
        let mut game = about_b();
        let all = [A, B, C];
        assert!(game.guess(1, A, Some(VC), B, &all).is_err(), "not open yet");
        open(&mut game, 1, &all).unwrap();
        assert!(game.guess(2, A, Some(VC), B, &all).is_err());
        assert_eq!(
            game.guess(1, A, None, B, &all),
            Err(CrackedError::NotInGameVoiceChannel)
        );
        assert!(game.guess(1, A, Some(VC), NEW, &all).is_err(), "not listed");
        game.end(A, false).unwrap();
        assert!(game.guess(1, A, Some(VC), B, &all).is_err(), "over");
    }

    #[test]
    fn the_round_is_over_once_everyone_has_guessed() {
        let mut game = about_b();
        let over = game.over();
        let all = [A, B, C, NEW];
        open(&mut game, 1, &all).unwrap();
        for who in [A, C, NEW] {
            game.guess(1, who, Some(VC), B, &all).unwrap();
            assert_eq!(*over.borrow(), 0, "B is waited for like anyone");
        }
        game.guess(1, B, Some(VC), B, &all).unwrap();
        assert_eq!(*over.borrow(), 1);
    }

    #[test]
    fn who_may_close_and_end() {
        let mut game = about_b();
        let over = game.over();
        assert!(game.close(A).is_err(), "no round is open");
        open(&mut game, 1, &[A, B, C]).unwrap();
        assert_eq!(game.close(B), Err(CrackedError::NotGameHost));
        game.close(A).unwrap();
        assert_eq!(*over.borrow(), 1);
        assert_eq!(game.end(B, false), Err(CrackedError::NotGameHost));
        game.end(B, true).unwrap();
        assert_eq!(*over.borrow(), usize::MAX);
    }

    #[test]
    fn nobody_who_left_is_asked_about_until_they_are_back() {
        let mut game = about_b();
        assert!(open(&mut game, 1, &[A, C]).is_none());
        assert!(open(&mut game, 1, &[]).is_none());
        assert!(open(&mut game, 1, &[A, B, C]).is_some());
    }

    /// The subject is drawn by player, not by fact: someone who leads every
    /// count is still only one of the people a round can be about.
    #[test]
    fn one_leader_does_not_take_every_round() {
        let fan = |artist: &str| MemberStats {
            songs: 5,
            top_artist: counted(artist, 4),
            ..MemberStats::default()
        };
        let mut first = HashMap::<UserId, usize>::new();
        for seed in 0..300 {
            let leader = MemberStats {
                songs: 90,
                seconds: 9000,
                artists: 9,
                streak_days: 9,
                skips: 9,
                shuffles: 9,
                clears: 9,
                pauses: 9,
                ..fan("x")
            };
            let mut game = game_of([leader, fan("y"), fan("z")], 5).unwrap();
            game.open_round(1, &[A, B, C], 0, 45, &mut StdRng::seed_from_u64(seed))
                .unwrap();
            *first
                .entry(game.finish_round().unwrap().statistic.subject)
                .or_default() += 1;
        }
        for who in [A, B, C] {
            assert!(first[&who] > 60, "{first:?}");
        }
    }
}
