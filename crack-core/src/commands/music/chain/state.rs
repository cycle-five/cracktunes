//! One server's song chain: its links, who may add the next one, and what
//! people made of each. No Discord and no queue here, so every rule is
//! tested on its own.

use crack_common::format::{cap, clip, escape, TrackLabel};
use crack_model::{colour, Button, ButtonStyle, Card, Footer, Row};
use crack_musicreco::video_id_from_url;
use serenity::all::{GenericChannelId, UserId};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt::Write as _;

/// Every song chain button and modal id starts with this.
pub(crate) const CHAIN_PREFIX: &str = "chain:";
/// The longest connection a player may write.
pub(super) const CONNECTION_MAX: u16 = 200;
/// How much of a title a card shows.
const TITLE_MAX: usize = 100;
/// The same, in a list of links.
const LISTED_TITLE_MAX: usize = 60;
/// How much of a connection a list of links shows.
const LISTED_CONNECTION_MAX: usize = 100;
/// How long a list of links may be. Discord allows 4096 characters for the
/// whole description; the rest is left for the scores.
const LIST_MAX: usize = 3000;
/// How many players the scores name.
const SCORES_MAX: usize = 10;

/// Ways two songs can connect, offered to whoever is stuck. Suggestions only:
/// any connection a player can put into words is allowed.
pub(super) const IDEAS: &[&str] = &[
    "a word both titles share",
    "the same year",
    "the same producer or songwriter",
    "a cover, a remix or a sample",
    "an artist who featured on the last one",
    "two artists from the same city",
    "the same film, show or game soundtrack",
    "the same opening instrument",
    "titles that make a sentence together",
    "titles that are opposites",
    "a title starting with the last one's final letter",
    "a colour, a number or an animal in both",
    "the same story, told from the other side",
    "a song that answers the last one's question",
    "artists who can't stand each other",
    "the same mood in a different genre",
    "the same genre, twenty years apart",
    "a memory that has both songs in it",
];

/// What someone thinks of a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Vote {
    /// It connects. Worth a point to whoever added it.
    Solid,
    /// It hardly connects. Worth nothing, and costs nothing.
    Stretch,
}

/// A song, as the chain remembers it.
#[derive(Debug, Clone)]
pub(super) struct Song {
    pub label: TrackLabel,
    pub thumbnail: Option<String>,
}

impl Song {
    /// What tells this song from another: the YouTube video, however its link
    /// was written, or else the link.
    fn key(&self) -> Option<String> {
        let url = self.label.url.as_deref()?;
        Some(video_id_from_url(url).unwrap_or_else(|| url.to_owned()))
    }
}

#[derive(Debug, Clone)]
struct Link {
    song: Song,
    /// `None` for a song that was already queued when the chain started.
    by: Option<UserId>,
    /// `None` for the first song, which has nothing to connect to.
    connection: Option<String>,
    votes: HashMap<UserId, Vote>,
    /// The idea at the foot of its card, kept so a redraw does not change it.
    idea: &'static str,
}

impl Link {
    fn count(&self, vote: Vote) -> usize {
        self.votes.values().filter(|v| **v == vote).count()
    }
}

/// Which link a player meant to connect to: the chain, and how many songs it
/// had when they started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Position {
    pub chain: u64,
    pub len: usize,
}

/// A running chain.
#[derive(Debug, Clone)]
pub(crate) struct Chain {
    id: u64,
    /// Where it was started, and where it is summed up if the bot leaves.
    text: GenericChannelId,
    links: Vec<Link>,
}

impl Chain {
    /// A new chain. `opener` is a song already in the queue to start from.
    pub(super) fn new(
        id: u64,
        text: GenericChannelId,
        opener: Option<Song>,
        idea: &'static str,
    ) -> Self {
        let links = opener
            .map(|song| Link {
                song,
                by: None,
                connection: None,
                votes: HashMap::new(),
                idea,
            })
            .into_iter()
            .collect();
        Self { id, text, links }
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn text(&self) -> GenericChannelId {
        self.text
    }

    pub(super) fn position(&self) -> Position {
        Position {
            chain: self.id,
            len: self.links.len(),
        }
    }

    /// The song the next one connects to.
    pub(super) fn last_song(&self) -> Option<&Song> {
        self.links.last().map(|link| &link.song)
    }

    fn last_title(&self) -> String {
        self.last_song()
            .map(|song| song.label.title_text(TITLE_MAX))
            .unwrap_or_default()
    }

    /// Whether `user` may connect a song to `at`, or why not. Asked before
    /// the song is looked up, and again once it is known. `alone`: nobody
    /// else is listening, so there is no one to take turns with.
    pub(super) fn check(
        &self,
        user: UserId,
        at: Position,
        connection: Option<&str>,
        alone: bool,
    ) -> Result<(), String> {
        if at.chain != self.id {
            return Err("That song chain has ended.".into());
        }
        let Some(last) = self.links.last() else {
            return Ok(());
        };
        if at.len != self.links.len() {
            return Err(format!(
                "Someone got in first with **{}**. Connect your song to that one instead.",
                self.last_title()
            ));
        }
        if last.by == Some(user) && !alone {
            return Err("You added the last song. Let someone else connect the next one.".into());
        }
        if connection.is_none_or(|c| c.trim().is_empty()) {
            return Err(format!(
                "Say how your song connects to **{}**.",
                self.last_title()
            ));
        }
        Ok(())
    }

    /// Refuse a song the chain already has.
    pub(super) fn check_new(&self, song: &Song) -> Result<(), String> {
        let key = song.key();
        if key.is_some() && self.links.iter().any(|link| link.song.key() == key) {
            return Err(format!(
                "**{}** is already in this chain. Pick another song.",
                song.label.title_text(TITLE_MAX)
            ));
        }
        Ok(())
    }

    /// Add a checked song. Its number, counted from one.
    pub(super) fn push(
        &mut self,
        song: Song,
        by: UserId,
        connection: Option<&str>,
        idea: &'static str,
    ) -> usize {
        // The first song connects to nothing, whatever was typed.
        let connection = connection
            .map(str::trim)
            .filter(|c| !c.is_empty() && !self.links.is_empty())
            .map(|c| clip(c, usize::from(CONNECTION_MAX)));
        self.links.push(Link {
            song,
            by: Some(by),
            connection,
            votes: HashMap::new(),
            idea,
        });
        self.links.len()
    }

    /// Record `user`'s vote on link `number`. The same vote again takes it
    /// back; the other one replaces it.
    pub(super) fn vote(
        &mut self,
        number: usize,
        user: UserId,
        vote: Vote,
    ) -> Result<(), &'static str> {
        let link = number
            .checked_sub(1)
            .and_then(|index| self.links.get_mut(index))
            .filter(|link| link.connection.is_some())
            .ok_or("There’s no link to vote on there.")?;
        if link.by == Some(user) {
            return Err("You can’t vote on your own link.");
        }
        if link.votes.get(&user) == Some(&vote) {
            link.votes.remove(&user);
        } else {
            link.votes.insert(user, vote);
        }
        Ok(())
    }

    /// The message shown when the chain starts.
    pub(super) fn start_card(&self, idea: &str) -> (Card, Vec<Row>) {
        let next = match self.last_song() {
            Some(song) => format!(
                "It starts from {}, already in the queue. Add a song that connects to it.",
                song.label.linked(TITLE_MAX)
            ),
            None => "Add any song to open it.".to_owned(),
        };
        let card = Card {
            title: Some("🔗 Song chain".into()),
            description: Some(format!(
                "{next}\n\nEach song connects to the one before it, in any way you can explain. \
                 Take turns: nobody adds two in a row."
            )),
            footer: Some(idea_footer(idea)),
            colour: Some(colour::BLURPLE),
            ..Card::default()
        };
        (card, vec![Row::Buttons(vec![self.add_button()])])
    }

    /// The message for link `number`, with its votes as they are now.
    pub(super) fn link_card(&self, number: usize) -> Option<(Card, Vec<Row>)> {
        let index = number.checked_sub(1)?;
        let link = self.links.get(index)?;
        let mut text = link.song.label.linked(TITLE_MAX);
        if let Some(connection) = &link.connection {
            let previous = index.checked_sub(1).and_then(|i| self.links.get(i))?;
            let _ = write!(
                text,
                "\nConnects to **{}**: {}",
                previous.song.label.title_text(TITLE_MAX),
                escape(connection)
            );
        }
        if let Some(by) = link.by {
            let _ = write!(text, "\nAdded by <@{by}>");
        }
        let mut buttons = vec![self.add_button()];
        if link.connection.is_some() {
            buttons.push(self.vote_button(link, number, Vote::Solid));
            buttons.push(self.vote_button(link, number, Vote::Stretch));
        }
        let card = Card {
            title: Some(format!("🔗 Song chain · #{number}")),
            description: Some(text),
            thumbnail: link.song.thumbnail.clone(),
            footer: Some(idea_footer(link.idea)),
            colour: Some(colour::BLURPLE),
            ..Card::default()
        };
        Some((card, vec![Row::Buttons(buttons)]))
    }

    /// The chain so far, for `/chain show`.
    pub(super) fn show_card(&self) -> (Card, Vec<Row>) {
        let text = if self.links.is_empty() {
            "No songs yet. Add any song to open it.".to_owned()
        } else {
            self.listed()
        };
        let card = Card {
            title: Some("🔗 Song chain so far".into()),
            description: Some(text),
            colour: Some(colour::BLURPLE),
            ..Card::default()
        };
        (card, vec![Row::Buttons(vec![self.add_button()])])
    }

    /// The finished chain: every link that fits, the strongest one, and who
    /// earned what. `None` if nobody added a song.
    pub(super) fn recap_card(&self) -> Option<Card> {
        let mut scores: HashMap<UserId, usize> = HashMap::new();
        for link in &self.links {
            if let Some(by) = link.by {
                *scores.entry(by).or_default() += link.count(Vote::Solid);
            }
        }
        if scores.is_empty() {
            return None;
        }
        let players = scores.len();
        let mut text = self.listed();
        if let Some((number, solid)) = self.top(Vote::Solid) {
            let _ = write!(
                text,
                "\n\n**Strongest link:** #{number}, {}",
                votes_text(solid)
            );
        }
        if let Some((number, stretch)) = self.top(Vote::Stretch) {
            let _ = write!(
                text,
                "\n**Biggest stretch:** #{number}, {}",
                votes_text(stretch)
            );
        }
        let mut scores: Vec<_> = scores.into_iter().filter(|(_, n)| *n > 0).collect();
        scores.sort_unstable_by_key(|(user, n)| (Reverse(*n), *user));
        if !scores.is_empty() {
            text.push_str("\n\n**Points**");
        }
        for (user, points) in scores.iter().take(SCORES_MAX) {
            let _ = write!(text, "\n<@{user}> · {points}");
        }
        let songs = self.links.len();
        Some(Card {
            title: Some(format!(
                "🔗 Song chain finished: {songs} {}, {players} {}",
                plural(songs, "song", "songs"),
                plural(players, "player", "players"),
            )),
            description: Some(text),
            colour: Some(colour::GOLD),
            ..Card::default()
        })
    }

    /// The link with the most of `vote` and how many, if any has one. The
    /// earliest wins a tie.
    fn top(&self, vote: Vote) -> Option<(usize, usize)> {
        self.links
            .iter()
            .enumerate()
            .map(|(index, link)| (index + 1, link.count(vote)))
            .filter(|(_, count)| *count > 0)
            .min_by_key(|(number, count)| (Reverse(*count), *number))
    }

    /// The links in order, the newest kept when they do not all fit.
    fn listed(&self) -> String {
        let mut kept: Vec<String> = Vec::new();
        let mut length = 0;
        for (index, link) in self.links.iter().enumerate().rev() {
            let mut line = String::new();
            if let Some(connection) = &link.connection {
                let _ = writeln!(
                    line,
                    "↳ {}",
                    escape(&cap(connection, LISTED_CONNECTION_MAX))
                );
            }
            let _ = write!(
                line,
                "{}\\. {}",
                index + 1,
                link.song.label.linked(LISTED_TITLE_MAX)
            );
            if let Some(by) = link.by {
                let _ = write!(line, " · <@{by}>");
            }
            length += line.chars().count() + 1;
            if length > LIST_MAX && !kept.is_empty() {
                kept.push(format!(
                    "*{} earlier {} not shown*",
                    index + 1,
                    plural(index + 1, "song", "songs")
                ));
                break;
            }
            kept.push(line);
        }
        kept.reverse();
        kept.join("\n")
    }

    fn add_button(&self) -> Button {
        Button {
            id: Press::Add.id(self.id),
            label: Some("Add a song".into()),
            emoji: Some("➕".into()),
            style: ButtonStyle::Primary,
            disabled: false,
        }
    }

    fn vote_button(&self, link: &Link, number: usize, vote: Vote) -> Button {
        let (name, emoji) = match vote {
            Vote::Solid => ("Solid", "🔗"),
            Vote::Stretch => ("Stretch", "🤔"),
        };
        Button {
            id: Press::Vote(number, vote).id(self.id),
            label: Some(match link.count(vote) {
                0 => name.to_owned(),
                n => format!("{name} · {n}"),
            }),
            emoji: Some(emoji.into()),
            style: ButtonStyle::Secondary,
            disabled: false,
        }
    }
}

fn idea_footer(idea: &str) -> Footer {
    Footer {
        text: format!("Stuck? Try {idea}."),
        icon_url: None,
    }
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 {
        one
    } else {
        many
    }
}

fn votes_text(n: usize) -> String {
    format!("{n} {}", plural(n, "vote", "votes"))
}

/// What a chain's button asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Press {
    Add,
    Vote(usize, Vote),
}

impl Press {
    pub(super) fn id(self, chain: u64) -> String {
        match self {
            Self::Add => format!("{CHAIN_PREFIX}{chain}:add"),
            Self::Vote(number, Vote::Solid) => format!("{CHAIN_PREFIX}{chain}:solid:{number}"),
            Self::Vote(number, Vote::Stretch) => format!("{CHAIN_PREFIX}{chain}:stretch:{number}"),
        }
    }

    /// The chain and the press an id stands for; `None` if it is not ours.
    pub(super) fn parse(id: &str) -> Option<(u64, Self)> {
        let (chain, rest) = id.strip_prefix(CHAIN_PREFIX)?.split_once(':')?;
        let press = match rest.split_once(':') {
            None if rest == "add" => Self::Add,
            Some(("solid", number)) => Self::Vote(number.parse().ok()?, Vote::Solid),
            Some(("stretch", number)) => Self::Vote(number.parse().ok()?, Vote::Stretch),
            _ => return None,
        };
        Some((chain.parse().ok()?, press))
    }
}

impl Position {
    /// The id of the modal that connects a song to this position.
    pub(super) fn modal_id(self) -> String {
        format!("{CHAIN_PREFIX}{}:after:{}", self.chain, self.len)
    }

    pub(super) fn parse(id: &str) -> Option<Self> {
        let (chain, len) = id.strip_prefix(CHAIN_PREFIX)?.split_once(":after:")?;
        Some(Self {
            chain: chain.parse().ok()?,
            len: len.parse().ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANN: UserId = UserId::new(1);
    const BOB: UserId = UserId::new(2);
    const CAT: UserId = UserId::new(3);

    fn song(title: &str, url: &str) -> Song {
        Song {
            label: TrackLabel {
                title: Some(title.into()),
                url: Some(url.into()),
                duration: None,
            },
            thumbnail: None,
        }
    }

    fn numbered(n: usize) -> Song {
        song(&format!("Song {n}"), &format!("https://example.com/{n}"))
    }

    fn empty() -> Chain {
        Chain::new(7, GenericChannelId::new(9), None, IDEAS[0])
    }

    /// Ann opened, Bob connected.
    fn two_links() -> Chain {
        let mut chain = empty();
        chain.push(numbered(1), ANN, None, IDEAS[0]);
        chain.push(numbered(2), BOB, Some("both are numbered"), IDEAS[1]);
        chain
    }

    #[test]
    fn the_first_song_needs_no_connection_and_the_next_one_does() {
        let mut chain = empty();
        assert_eq!(chain.check(ANN, chain.position(), None, false), Ok(()));
        chain.push(numbered(1), ANN, Some("ignored"), IDEAS[0]);
        assert_eq!(chain.links[0].connection, None);
        for blank in [None, Some(""), Some("  ")] {
            let refused = chain.check(BOB, chain.position(), blank, false);
            assert!(refused.unwrap_err().contains("**Song 1**"), "{blank:?}");
        }
        assert_eq!(
            chain.check(BOB, chain.position(), Some("same key"), false),
            Ok(())
        );
    }

    #[test]
    fn a_queued_song_can_open_the_chain_and_anyone_may_follow_it() {
        let chain = Chain::new(7, GenericChannelId::new(9), Some(numbered(1)), IDEAS[0]);
        assert_eq!(chain.position().len, 1);
        assert_eq!(
            chain.check(ANN, chain.position(), Some("why"), false),
            Ok(())
        );
        assert!(chain.check(ANN, chain.position(), None, false).is_err());
        assert!(chain.recap_card().is_none(), "nobody has played yet");
    }

    #[test]
    fn nobody_goes_twice_in_a_row_unless_they_are_alone() {
        let chain = two_links();
        let at = chain.position();
        assert!(chain.check(BOB, at, Some("why"), false).is_err());
        assert_eq!(chain.check(BOB, at, Some("why"), true), Ok(()));
        assert_eq!(chain.check(ANN, at, Some("why"), false), Ok(()));
    }

    #[test]
    fn a_song_meant_for_an_older_link_is_refused() {
        let mut chain = two_links();
        let before = chain.position();
        chain.push(numbered(3), ANN, Some("quicker"), IDEAS[0]);
        let refused = chain.check(CAT, before, Some("why"), false).unwrap_err();
        assert!(refused.contains("**Song 3**"), "{refused}");
        let other = Position {
            chain: 8,
            ..chain.position()
        };
        assert!(chain
            .check(CAT, other, Some("why"), false)
            .unwrap_err()
            .contains("ended"));
    }

    #[test]
    fn a_song_is_used_once_however_its_link_is_written() {
        let mut chain = empty();
        chain.push(
            song("A", "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=4"),
            ANN,
            None,
            IDEAS[0],
        );
        assert!(chain
            .check_new(&song("B", "https://youtu.be/dQw4w9WgXcQ"))
            .is_err());
        assert_eq!(chain.check_new(&numbered(1)), Ok(()));
        // Two songs without a link are not the same song.
        let mut unknown = numbered(1);
        unknown.label.url = None;
        chain.push(unknown.clone(), BOB, Some("why"), IDEAS[0]);
        assert_eq!(chain.check_new(&unknown), Ok(()));
    }

    #[test]
    fn a_vote_can_be_changed_and_taken_back() {
        let mut chain = two_links();
        chain.vote(2, ANN, Vote::Solid).unwrap();
        assert_eq!(chain.links[1].count(Vote::Solid), 1);
        chain.vote(2, ANN, Vote::Stretch).unwrap();
        assert_eq!(chain.links[1].count(Vote::Solid), 0);
        assert_eq!(chain.links[1].count(Vote::Stretch), 1);
        chain.vote(2, ANN, Vote::Stretch).unwrap();
        assert_eq!(chain.links[1].count(Vote::Stretch), 0);
    }

    #[test]
    fn only_someone_elses_connection_can_be_voted_on() {
        let mut chain = two_links();
        assert!(chain.vote(2, BOB, Vote::Solid).is_err(), "their own");
        assert!(chain.vote(1, BOB, Vote::Solid).is_err(), "the opener");
        assert!(chain.vote(0, ANN, Vote::Solid).is_err());
        assert!(chain.vote(3, ANN, Vote::Solid).is_err());
    }

    #[test]
    fn a_link_card_says_what_connects_and_shows_the_votes() {
        let mut chain = two_links();
        chain.links[1].connection = Some("*both* <@5>".into());
        chain.vote(2, ANN, Vote::Solid).unwrap();
        let (card, rows) = chain.link_card(2).unwrap();
        let text = card.description.unwrap();
        assert!(text.contains("Connects to **Song 1**"), "{text}");
        assert!(text.contains(r"\*both\* \<\@5\>"), "{text}");
        assert!(text.contains("Added by <@2>"), "{text}");
        let Row::Buttons(buttons) = &rows[0] else {
            panic!("buttons");
        };
        let labels: Vec<_> = buttons.iter().filter_map(|b| b.label.as_deref()).collect();
        assert_eq!(labels, ["Add a song", "Solid · 1", "Stretch"]);
        // The opener connects to nothing, so there is nothing to vote on.
        let (_, rows) = chain.link_card(1).unwrap();
        assert!(matches!(&rows[0], Row::Buttons(b) if b.len() == 1));
        assert!(chain.link_card(3).is_none());
        assert!(chain.link_card(0).is_none());
    }

    #[test]
    fn the_recap_counts_songs_players_and_points() {
        let mut chain = two_links();
        chain.push(numbered(3), CAT, Some("why"), IDEAS[0]);
        chain.vote(2, ANN, Vote::Solid).unwrap();
        chain.vote(2, CAT, Vote::Solid).unwrap();
        chain.vote(3, ANN, Vote::Stretch).unwrap();
        let card = chain.recap_card().unwrap();
        let title = card.title.unwrap();
        assert!(title.ends_with("3 songs, 3 players"), "{title}");
        let text = card.description.unwrap();
        assert!(text.contains("**Strongest link:** #2, 2 votes"), "{text}");
        assert!(text.contains("**Biggest stretch:** #3, 1 vote"), "{text}");
        assert!(text.ends_with("**Points**\n<@2> · 2"), "{text}");
    }

    #[test]
    fn a_long_chain_keeps_its_newest_links_and_fits_in_a_message() {
        let mut chain = empty();
        let long = "*".repeat(200);
        for n in 1..=200 {
            let by = UserId::new(1_000_000_000_000_000_000 + n);
            chain.push(
                song(&long, &format!("https://example.com/{n}")),
                by,
                Some(&long),
                IDEAS[0],
            );
            for voter in 1..=n {
                let voter = UserId::new(1_000_000_000_000_000_000 + voter);
                let _ = chain.vote(usize::try_from(n).unwrap(), voter, Vote::Solid);
            }
        }
        let text = chain.recap_card().unwrap().description.unwrap();
        assert!(text.chars().count() <= 4096, "{}", text.chars().count());
        assert!(text.contains("earlier songs not shown"), "{text}");
        assert!(text.contains("\n200\\. "), "{text}");
        let (card, _) = chain.link_card(200).unwrap();
        assert!(card.description.unwrap().chars().count() <= 4096);
    }

    #[test]
    fn button_and_modal_ids_read_back_and_are_not_confused() {
        for press in [
            Press::Add,
            Press::Vote(3, Vote::Solid),
            Press::Vote(12, Vote::Stretch),
        ] {
            assert_eq!(Press::parse(&press.id(7)), Some((7, press)));
            assert_eq!(Position::parse(&press.id(7)), None);
        }
        let at = Position { chain: 7, len: 3 };
        assert_eq!(Position::parse(&at.modal_id()), Some(at));
        assert_eq!(Press::parse(&at.modal_id()), None);
        for bad in [
            "chain:",
            "chain:x:add",
            "chain:7",
            "chain:7:solid",
            "np:7:add",
        ] {
            assert_eq!(Press::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_idea_reads_as_a_suggestion_and_fits_a_placeholder() {
        for idea in IDEAS {
            assert!(idea.chars().count() <= 90, "{idea}");
            assert!(!idea.ends_with('.'), "{idea}");
        }
    }
}
