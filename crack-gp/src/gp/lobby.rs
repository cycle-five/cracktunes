//! The lobby `/aa start` opens: pick a mode, set it up, and for Wrong Prompt
//! collect the players who want in. It holds no game. The command reads the
//! settings out of it when the host presses Start.

use super::state::{
    GpClip, GpReveal, GP_DEFAULT_ROUNDS, GP_DEFAULT_TIMER_SECS, GP_MAX_PLAYERS,
    GP_WRONG_PROMPT_MIN_PLAYERS,
};
use super::statistic::{STAT_DEFAULT_ROUNDS, STAT_DEFAULT_TIMER_SECS, STAT_NOT_ALLOWED};
use super::ui::{field, mention};
use crate::gp_prompts::{GpCategories, GpCategory, WrongPromptTheme, WrongPromptThemes};
use ::serenity::all::{ChannelId, GenericChannelId, MessageId, UserId};
use crack_common::{
    errors::CrackedError,
    format::{clip, FIELD_MAX},
    messages::GP_TITLE,
    render::Rendered,
    CrackedResult,
};
use crack_model::{colour, Button, ButtonStyle, Card, Row, Select, SelectOption};
use crack_types::discord::ToRef;
use std::time::Duration;

/// Custom ids look like `gplobby:<lobby id>:<action>`. Not under
/// [`GP_CUSTOM_ID_PREFIX`](super::GP_CUSTOM_ID_PREFIX): the lobby's own
/// collector answers them, and the global handler would answer them first.
pub const LOBBY_CUSTOM_ID_PREFIX: &str = "gplobby:";
/// How long the lobby waits for the next click before it gives up.
pub const LOBBY_TIMEOUT_SECS: u64 = 300;

const WRONG_PROMPT_DEFAULT_ROUNDS: u32 = 3;
const ROUND_CHOICES: [u32; 8] = [1, 2, 3, 5, 7, 10, 15, 20];
const TIMER_CHOICES: [u64; 8] = [45, 60, 90, 120, 180, 240, 300, 600];
const CLIP_CHOICES: [u64; 6] = [20, 30, 45, 60, 90, 120];
/// The clip menu's value for playing songs whole.
const WHOLE_SONGS: &str = "whole";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LobbyMode {
    Classic,
    WrongPrompt,
    Statistic,
}

impl LobbyMode {
    pub const ALL: [Self; 3] = [Self::Classic, Self::WrongPrompt, Self::Statistic];

    pub fn label(self) -> &'static str {
        match self {
            Self::Classic => "Classic",
            Self::WrongPrompt => "Wrong Prompt",
            Self::Statistic => "Guess the Statistic",
        }
    }

    fn emoji(self) -> &'static str {
        match self {
            Self::Classic => "🎭",
            Self::WrongPrompt => "🕵️",
            Self::Statistic => "📊",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Self::Classic => "Everyone secretly sends a song for the same prompt. Guess whose is whose.",
            Self::WrongPrompt => "One player gets a different prompt. Find their song. 4 to 25 players, who join first.",
            Self::Statistic => "Guess who in the voice channel a fact from the queue history is about. No songs to send.",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::WrongPrompt => "wrong_prompt",
            Self::Statistic => "statistic",
        }
    }
}

/// What a click asks the command to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LobbyPress {
    /// Redraw the card.
    Update,
    /// Tell the presser something; the card stays as it is.
    Say(String),
    Start,
    Cancel,
}

/// A game being set up.
#[derive(Debug, Clone)]
pub struct GpLobby {
    /// Tells this lobby's buttons from an earlier one's.
    pub id: u64,
    pub host: UserId,
    pub voice: ChannelId,
    pub message: Option<(GenericChannelId, MessageId)>,
    pub mode: Option<LobbyMode>,
    /// None ticked is all of them.
    pub categories: Vec<GpCategory>,
    pub themes: Vec<WrongPromptTheme>,
    /// `None` until someone chooses, so each mode shows its own default.
    pub rounds: Option<u32>,
    pub timer_secs: Option<u64>,
    pub clip_start: Duration,
    /// `None` plays songs whole.
    pub clip_length: Option<Duration>,
    pub reveal: GpReveal,
    pub round_results: bool,
    /// Who opted in to Wrong Prompt.
    pub joined: Vec<UserId>,
    /// Does the server allow Guess the Statistic? Off, its button is greyed out
    /// and the card says how to turn it on: refusing it only at Start would
    /// throw the host's lobby away.
    pub statistic_allowed: bool,
}

impl GpLobby {
    pub fn rounds(&self) -> u32 {
        self.rounds.unwrap_or(match self.mode {
            Some(LobbyMode::WrongPrompt) => WRONG_PROMPT_DEFAULT_ROUNDS,
            Some(LobbyMode::Statistic) => STAT_DEFAULT_ROUNDS,
            Some(LobbyMode::Classic) | None => GP_DEFAULT_ROUNDS,
        })
    }

    pub fn timer_secs(&self) -> u64 {
        self.timer_secs.unwrap_or(match self.mode {
            Some(LobbyMode::Statistic) => STAT_DEFAULT_TIMER_SECS,
            _ => GP_DEFAULT_TIMER_SECS,
        })
    }

    pub fn clip(&self) -> Option<GpClip> {
        self.clip_length.map(|length| GpClip {
            start: self.clip_start,
            length,
        })
    }

    pub fn categories(&self) -> GpCategories {
        GpCategories::new(self.categories.iter().copied()).unwrap_or_else(GpCategories::all)
    }

    pub fn themes(&self) -> WrongPromptThemes {
        WrongPromptThemes::new(self.themes.iter().copied()).unwrap_or_else(WrongPromptThemes::all)
    }

    /// Opt in. `present` are the non-bot members of the voice channel.
    pub fn join(&mut self, user: UserId, present: &[UserId]) -> CrackedResult<()> {
        if !present.contains(&user) {
            return Err(CrackedError::NotInGameVoiceChannel);
        }
        if self.joined.contains(&user) {
            return Err(CrackedError::Other("You're already in."));
        }
        if self.joined.len() >= GP_MAX_PLAYERS {
            return Err(CrackedError::TooManyPlayers(GP_MAX_PLAYERS));
        }
        self.joined.push(user);
        Ok(())
    }

    /// Handle a click on the lobby's card. Anyone in the voice channel may join
    /// or leave; everything else is the host's.
    pub fn press(
        &mut self,
        user: UserId,
        present: &[UserId],
        action: &str,
        values: &[&str],
    ) -> LobbyPress {
        match action {
            "join" => {
                return match self.join(user, present) {
                    Ok(()) => LobbyPress::Update,
                    Err(err) => LobbyPress::Say(err.to_string()),
                };
            },
            "leave" => {
                if !self.joined.contains(&user) {
                    return LobbyPress::Say("You haven't joined.".into());
                }
                self.joined.retain(|joined| *joined != user);
                return LobbyPress::Update;
            },
            _ => {},
        }
        if user != self.host {
            return LobbyPress::Say(format!(
                "🙅 Only {}, who ran `/aa start`, can do that.",
                mention(&self.host.to_ref())
            ));
        }
        let number = values.first().and_then(|value| value.parse::<u64>().ok());
        match action {
            "cancel" => return LobbyPress::Cancel,
            "start" => return self.start(present),
            "back" => self.mode = None,
            "category" => {
                self.categories = values
                    .iter()
                    .filter_map(|key| GpCategory::from_key(key))
                    .collect();
            },
            "theme" => {
                self.themes = values
                    .iter()
                    .filter_map(|key| WrongPromptTheme::from_key(key))
                    .collect();
            },
            "rounds" => self.rounds = number.and_then(|n| u32::try_from(n).ok()).or(self.rounds),
            "timer" => self.timer_secs = number.or(self.timer_secs),
            "clip" => self.clip_length = number.map(Duration::from_secs),
            "reveal" => {
                self.reveal = match self.reveal {
                    GpReveal::Round => GpReveal::Song,
                    GpReveal::Song => GpReveal::Round,
                };
            },
            _ => {
                let picked = LobbyMode::ALL
                    .into_iter()
                    .find(|mode| mode.action() == action);
                if picked == Some(LobbyMode::Statistic) && !self.statistic_allowed {
                    return LobbyPress::Say(STAT_NOT_ALLOWED.into());
                }
                self.mode = picked.or(self.mode);
            },
        }
        LobbyPress::Update
    }

    fn start(&self, present: &[UserId]) -> LobbyPress {
        if self.mode == Some(LobbyMode::WrongPrompt) {
            let ready = self.joined.iter().filter(|u| present.contains(u)).count();
            if ready < GP_WRONG_PROMPT_MIN_PLAYERS {
                return LobbyPress::Say(format!(
                    "Wrong Prompt needs at least {GP_WRONG_PROMPT_MIN_PLAYERS} players who have joined and are in the voice channel. There are {ready} right now."
                ));
            }
        }
        LobbyPress::Start
    }

    fn custom_id(&self, action: &str) -> String {
        format!("{}{action}", lobby_id_prefix(self.id))
    }

    fn button(&self, action: &str, label: &str, style: ButtonStyle) -> Button {
        Button {
            id: self.custom_id(action),
            label: Some(label.to_owned()),
            emoji: None,
            style,
            disabled: false,
        }
    }

    fn select(
        &self,
        action: &str,
        placeholder: &str,
        several: bool,
        options: Vec<SelectOption>,
    ) -> Row {
        Row::Select(Select {
            id: self.custom_id(action),
            placeholder: Some(placeholder.to_owned()),
            min: Some(u8::from(!several)),
            max: Some(if several { options.len() as u8 } else { 1 }),
            options,
        })
    }

    fn rows(&self) -> Vec<Row> {
        let cancel = self.button("cancel", "Cancel", ButtonStyle::Secondary);
        let Some(mode) = self.mode else {
            let mut buttons: Vec<Button> = LobbyMode::ALL
                .into_iter()
                .map(|mode| Button {
                    emoji: Some(mode.emoji().to_owned()),
                    disabled: mode == LobbyMode::Statistic && !self.statistic_allowed,
                    ..self.button(mode.action(), mode.label(), ButtonStyle::Primary)
                })
                .collect();
            buttons.push(cancel);
            return vec![Row::Buttons(buttons)];
        };
        let mut rows = Vec::with_capacity(5);
        let mut buttons = Vec::with_capacity(5);
        match mode {
            LobbyMode::Classic => {
                let options = GpCategory::CATEGORIES.iter().filter_map(|category| {
                    Some(SelectOption {
                        label: category.display().to_owned(),
                        value: category.key()?.to_owned(),
                        default: self.categories.contains(category),
                    })
                });
                rows.push(self.select(
                    "category",
                    "Categories: 🎲 Random (all of them)",
                    true,
                    options.collect(),
                ));
            },
            LobbyMode::WrongPrompt => {
                let options = WrongPromptTheme::ALL.iter().map(|theme| SelectOption {
                    label: theme.label().to_owned(),
                    value: theme.key().to_owned(),
                    default: self.themes.contains(theme),
                });
                rows.push(self.select(
                    "theme",
                    "Themes: 🎲 Random (all of them)",
                    true,
                    options.collect(),
                ));
                buttons.push(self.button("join", "Join", ButtonStyle::Primary));
                buttons.push(self.button("leave", "Leave", ButtonStyle::Secondary));
            },
            LobbyMode::Statistic => {},
        }
        let rounds = number_options(
            &ROUND_CHOICES.map(u64::from),
            Some(u64::from(self.rounds())),
            |n| format!("{n} {}", if n == 1 { "round" } else { "rounds" }),
        );
        rows.push(self.select("rounds", "Rounds", false, rounds));
        let to_do = if mode == LobbyMode::Statistic {
            "to guess"
        } else {
            "to send a song"
        };
        let timer = number_options(&TIMER_CHOICES, Some(self.timer_secs()), |n| {
            format!("{n} seconds {to_do}")
        });
        rows.push(self.select("timer", "Timer", false, timer));
        if mode != LobbyMode::Statistic {
            let length = self.clip_length.map(|length| length.as_secs());
            let mut clips = number_options(&CLIP_CHOICES, length, |n| {
                format!("Play {n} seconds of each song")
            });
            clips.push(SelectOption {
                label: "Play whole songs".into(),
                value: WHOLE_SONGS.into(),
                default: length.is_none(),
            });
            rows.push(self.select("clip", "Clip length", false, clips));
        }
        buttons.push(self.button("start", "Start", ButtonStyle::Success));
        if mode == LobbyMode::Classic {
            let label = match self.reveal {
                GpReveal::Round => "Reveal after each song",
                GpReveal::Song => "Reveal at the end of the round",
            };
            buttons.push(self.button("reveal", label, ButtonStyle::Secondary));
        }
        buttons.push(self.button("back", "Change mode", ButtonStyle::Secondary));
        buttons.push(cancel);
        rows.push(Row::Buttons(buttons));
        rows
    }

    fn card(&self) -> Card {
        let host = mention(&self.host.to_ref());
        let Some(mode) = self.mode else {
            let modes: Vec<String> = LobbyMode::ALL
                .iter()
                .map(|mode| {
                    let off = if *mode == LobbyMode::Statistic && !self.statistic_allowed {
                        " **Off on this server**: someone who can manage the server can turn it on with `/aa statistic allow:true`."
                    } else {
                        ""
                    };
                    format!("{} **{}**: {}{off}", mode.emoji(), mode.label(), mode.summary())
                })
                .collect();
            return Card {
                title: Some(GP_TITLE.into()),
                description: Some(format!("{host}, pick a mode.\n\n{}", modes.join("\n"))),
                colour: Some(colour::FOOYOO),
                ..Card::default()
            };
        };
        let mut fields = Vec::new();
        match mode {
            LobbyMode::Classic => fields.push(field(
                "Categories",
                clip(&self.categories().display(), FIELD_MAX),
                false,
            )),
            LobbyMode::WrongPrompt => {
                fields.push(field(
                    "Themes",
                    clip(&self.themes().display(), FIELD_MAX),
                    false,
                ));
            },
            LobbyMode::Statistic => {},
        }
        fields.push(field("Rounds", self.rounds().to_string(), true));
        let timer = if mode == LobbyMode::Statistic {
            "Time to guess"
        } else {
            "Time to send a song"
        };
        fields.push(field(timer, format!("{} seconds", self.timer_secs()), true));
        if mode != LobbyMode::Statistic {
            let songs = self.clip().map_or("Whole songs".to_owned(), |c| {
                format!(
                    "{} seconds each, from {} seconds in",
                    c.length.as_secs(),
                    c.start.as_secs()
                )
            });
            fields.push(field("Songs", songs, true));
        }
        if mode == LobbyMode::Classic {
            let reveal = match self.reveal {
                GpReveal::Round => "At the end of the round",
                GpReveal::Song => "After each song",
            };
            fields.push(field("Names revealed", reveal, true));
        }
        let who = match mode {
            LobbyMode::WrongPrompt => {
                let players: Vec<String> = self
                    .joined
                    .iter()
                    .map(|user| mention(&user.to_ref()))
                    .collect();
                fields.push(field(
                    format!("Players ({})", players.len()),
                    if players.is_empty() {
                        "Nobody yet".to_owned()
                    } else {
                        clip(&players.join(", "), FIELD_MAX)
                    },
                    false,
                ));
                format!("Press **Join** to play. It takes at least {GP_WRONG_PROMPT_MIN_PLAYERS} players, and {host} starts the game.")
            },
            LobbyMode::Classic => {
                format!("Everyone in the voice channel can play. {host} starts the game.")
            },
            LobbyMode::Statistic => {
                format!("Everyone in the voice channel plays. {host} starts the game.")
            },
        };
        Card {
            title: Some(format!("{GP_TITLE} · {}", mode.label())),
            description: Some(format!("{}\n\n{who}", mode.summary())),
            fields,
            colour: Some(colour::FOOYOO),
            ..Card::default()
        }
    }

    pub(in crate::gp) fn render(&self) -> Rendered {
        Rendered::card(self.card()).with_rows(self.rows())
    }
}

/// What every custom id of lobby `id` starts with.
pub fn lobby_id_prefix(id: u64) -> String {
    format!("{LOBBY_CUSTOM_ID_PREFIX}{id}:")
}

/// Menu options for `choices`, plus the current value if a command option set
/// one that is not among them.
fn number_options(
    choices: &[u64],
    current: Option<u64>,
    label: impl Fn(u64) -> String,
) -> Vec<SelectOption> {
    let mut numbers = choices.to_vec();
    numbers.extend(current);
    numbers.sort_unstable();
    numbers.dedup();
    numbers
        .into_iter()
        .map(|n| SelectOption {
            label: label(n),
            value: n.to_string(),
            default: current == Some(n),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{A, B, C, D, VC};
    use super::*;

    const ALL: [UserId; 4] = [A, B, C, D];

    fn lobby(mode: Option<LobbyMode>) -> GpLobby {
        GpLobby {
            id: 7,
            host: A,
            voice: VC,
            message: None,
            mode,
            categories: Vec::new(),
            themes: Vec::new(),
            rounds: None,
            timer_secs: None,
            clip_start: Duration::from_secs(30),
            clip_length: Some(Duration::from_secs(45)),
            reveal: GpReveal::Round,
            round_results: true,
            joined: vec![A],
            statistic_allowed: true,
        }
    }

    fn ids(lobby: &GpLobby) -> Vec<String> {
        lobby
            .rows()
            .into_iter()
            .flat_map(|row| match row {
                Row::Buttons(buttons) => buttons.into_iter().map(|b| b.id).collect(),
                Row::Select(menu) => vec![menu.id],
            })
            .collect()
    }

    #[test]
    fn both_song_modes_give_180_seconds() {
        for mode in [LobbyMode::Classic, LobbyMode::WrongPrompt] {
            assert_eq!(lobby(Some(mode)).timer_secs(), 180);
        }
        assert_eq!(lobby(Some(LobbyMode::Statistic)).timer_secs(), 45);
    }

    #[test]
    fn picking_a_mode_shows_its_settings() {
        let mut l = lobby(None);
        assert_eq!(l.rows().len(), 1);
        assert_eq!(l.press(A, &ALL, "wrong_prompt", &[]), LobbyPress::Update);
        assert_eq!(l.mode, Some(LobbyMode::WrongPrompt));
        assert!(ids(&l).contains(&"gplobby:7:join".to_owned()));
        l.press(A, &ALL, "back", &[]);
        l.press(A, &ALL, "classic", &[]);
        assert!(!ids(&l).contains(&"gplobby:7:join".to_owned()));
    }

    #[test]
    fn guess_the_statistic_is_greyed_out_where_the_server_has_it_off() {
        let off = |l: &GpLobby| -> Vec<String> {
            let [Row::Buttons(buttons)] = &l.rows()[..] else {
                panic!("the mode step is one row of buttons");
            };
            let off = buttons.iter().filter(|b| b.disabled);
            off.map(|b| b.id.clone()).collect()
        };
        let mut l = lobby(None);
        assert!(off(&l).is_empty());
        assert!(!l.card().description.unwrap().contains("allow:true"));

        l.statistic_allowed = false;
        assert_eq!(off(&l), ["gplobby:7:statistic"]);
        assert!(l.card().description.unwrap().contains("allow:true"));
        // A click from a card drawn before it was turned off.
        assert_eq!(
            l.press(A, &ALL, "statistic", &[]),
            LobbyPress::Say(STAT_NOT_ALLOWED.into())
        );
        assert_eq!(l.mode, None);
    }

    /// Discord's limits: five rows, five buttons a row, one default in a
    /// single-choice menu, 25 options. Every id is the lobby's own.
    #[test]
    fn every_card_fits_discord() {
        for mode in [None].into_iter().chain(LobbyMode::ALL.map(Some)) {
            let mut l = lobby(mode);
            l.rounds = Some(4);
            l.timer_secs = Some(77);
            let rows = l.rows();
            assert!(rows.len() <= 5, "{mode:?}");
            for row in rows {
                match row {
                    Row::Buttons(buttons) => assert!(buttons.len() <= 5, "{mode:?}"),
                    Row::Select(menu) => {
                        assert!(menu.options.len() <= 25);
                        let defaults = menu.options.iter().filter(|o| o.default).count();
                        assert_eq!(defaults, usize::from(menu.max == Some(1)), "{}", menu.id);
                    },
                }
            }
            for id in ids(&l) {
                assert!(id.starts_with(&lobby_id_prefix(7)));
                assert!(!id.starts_with(super::super::GP_CUSTOM_ID_PREFIX));
                assert!(id.len() <= 100);
            }
        }
    }

    #[test]
    fn the_host_changes_settings_and_nobody_else_does() {
        let mut l = lobby(Some(LobbyMode::Classic));
        for action in ["start", "cancel", "back", "rounds", "wrong_prompt"] {
            assert!(
                matches!(l.press(B, &ALL, action, &["9"]), LobbyPress::Say(_)),
                "{action}"
            );
        }
        assert_eq!(l.mode, Some(LobbyMode::Classic));
        assert_eq!(l.rounds(), 5);
        l.press(A, &ALL, "rounds", &["7"]);
        l.press(A, &ALL, "timer", &["240"]);
        l.press(A, &ALL, "category", &["car", "chill"]);
        l.press(A, &ALL, "reveal", &[]);
        assert_eq!((l.rounds(), l.timer_secs()), (7, 240));
        assert_eq!(l.categories, [GpCategory::Car, GpCategory::Chill]);
        assert_eq!(l.reveal, GpReveal::Song);
        l.press(A, &ALL, "clip", &[WHOLE_SONGS]);
        assert_eq!(l.clip(), None);
        l.press(A, &ALL, "clip", &["60"]);
        assert_eq!(l.clip().unwrap().length, Duration::from_secs(60));
        l.press(A, &ALL, "category", &[]);
        assert!(l.categories().is_all(), "none ticked is all of them");
        assert_eq!(l.press(A, &ALL, "start", &[]), LobbyPress::Start);
        assert_eq!(l.press(A, &ALL, "cancel", &[]), LobbyPress::Cancel);
    }

    #[test]
    fn wrong_prompt_starts_once_four_have_joined_and_are_in_voice() {
        let mut l = lobby(Some(LobbyMode::WrongPrompt));
        let outsider = UserId::new(900);
        assert!(matches!(
            l.press(outsider, &ALL, "join", &[]),
            LobbyPress::Say(_)
        ));
        for user in [B, C] {
            assert_eq!(l.press(user, &ALL, "join", &[]), LobbyPress::Update);
        }
        assert!(matches!(l.press(B, &ALL, "join", &[]), LobbyPress::Say(_)));
        assert!(matches!(l.press(A, &ALL, "start", &[]), LobbyPress::Say(_)));
        l.press(D, &ALL, "join", &[]);
        assert_eq!(l.press(A, &ALL, "start", &[]), LobbyPress::Start);
        assert!(
            matches!(l.press(A, &[A, B, C], "start", &[]), LobbyPress::Say(_)),
            "dave joined but left the channel"
        );
        l.press(D, &ALL, "leave", &[]);
        assert_eq!(l.joined, [A, B, C]);
        assert!(matches!(l.press(D, &ALL, "leave", &[]), LobbyPress::Say(_)));
    }

    #[test]
    fn the_lobby_is_full_at_25() {
        let mut l = lobby(Some(LobbyMode::WrongPrompt));
        l.joined = (1..=25).map(UserId::new).collect();
        assert!(matches!(l.press(D, &ALL, "join", &[]), LobbyPress::Say(_)));
        assert_eq!(l.joined.len(), 25);
    }
}
