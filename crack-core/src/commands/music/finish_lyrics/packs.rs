//! Song packs for Finish the Lyrics, loaded at runtime.
//!
//! 🔒 No pack with lyric text ships in this repository, its release archives
//! or its images: lyrics are copyrighted, and the repository is public. The
//! bot reads its packs from the folder named by `finish_lyrics_packs_dir`
//! (`FINISH_LYRICS_PACKS_DIR`), mounted in at deploy time. The one pack in the
//! repository, `docs/finish-lyrics/example-pack.json`, is a public-domain song
//! that documents the format and gives the tests something to run on; the bot
//! does not load it.
//!
//! The format, one pack per `.json` file:
//!
//! - `id`, `name`: the pack's id (what `/finishlyrics start pack:` takes) and
//!   its display name.
//! - `rounds_per_game`, `answer_window_seconds`.
//! - `cards`: the pack's own songs (see [`Card`]).
//! - `include` (optional): other packs whose own cards this pack also plays,
//!   each `{ "pack": "<id>", "max_year": <year> }`, `max_year` optional. A
//!   pack can be nothing but includes ("top hits" from the decade packs).
//!
//! A file that does not parse, or a pack that cannot play a full game, is
//! logged and left out; the others still load.

use serde::Deserialize;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// Longest clip the game plays, in milliseconds.
const MAX_CLIP_MS: u64 = 30_000;
/// Shortest clip worth guessing from, in milliseconds.
const MIN_CLIP_MS: u64 = 1_000;
/// Discord's limit for a button label is 80 characters.
const MAX_CHOICE_LEN: usize = 80;

#[derive(Clone, Deserialize)]
pub(super) struct Pack {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) rounds_per_game: usize,
    pub(super) answer_window_seconds: u64,
    #[serde(default)]
    pub(super) cards: Vec<Card>,
    #[serde(default)]
    include: Vec<Include>,
}

/// Another pack's own cards, played as part of this one.
#[derive(Clone, Deserialize)]
struct Include {
    pack: String,
    /// Only songs released (or films made) in or before this year.
    #[serde(default)]
    max_year: Option<u16>,
}

#[derive(Clone, Deserialize)]
pub(super) struct Card {
    pub(super) id: String,
    pub(super) song: String,
    #[serde(flatten)]
    pub(super) recording: Recording,
    pub(super) accepted_answers: Vec<String>,
    pub(super) distractors: [String; 3],
    pub(super) youtube_url: String,
    pub(super) clip_start_ms: u64,
    pub(super) clip_cutoff_ms: u64,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum Recording {
    Film { film: String, year: u16 },
    Artist { artist: String, year: u16 },
}

impl Recording {
    fn year(&self) -> u16 {
        match self {
            Self::Film { year, .. } | Self::Artist { year, .. } => *year,
        }
    }
}

static PACKS: OnceLock<Vec<Pack>> = OnceLock::new();

/// The bot's packs, read from `dir` the first time they are asked for and
/// kept until the bot restarts. No folder configured: no packs.
pub(super) fn packs(dir: Option<&str>) -> &'static [Pack] {
    PACKS.get_or_init(|| match dir {
        Some(dir) => load_dir(Path::new(dir)),
        None => {
            tracing::info!("finish_lyrics_packs_dir is not set: Finish the Lyrics has no packs");
            Vec::new()
        },
    })
}

/// Every pack in `dir`, sorted by id.
fn load_dir(dir: &Path) -> Vec<Pack> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!("Finish the Lyrics packs in {}: {error}", dir.display());
            return Vec::new();
        },
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    let parsed = files
        .iter()
        .filter_map(|path| {
            let read = std::fs::read_to_string(path).map_err(|e| e.to_string());
            match read.and_then(|text| parse(&text)) {
                Ok(pack) => Some(pack),
                Err(error) => {
                    tracing::warn!(
                        "Finish the Lyrics pack {} left out: {error}",
                        path.display()
                    );
                    None
                },
            }
        })
        .collect();
    let packs = resolve(parsed);
    tracing::info!(
        "Finish the Lyrics: {} pack(s) from {}",
        packs.len(),
        dir.display()
    );
    packs
}

pub(super) fn parse(text: &str) -> Result<Pack, String> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// Fill in each pack's includes from the other packs' own cards, then keep
/// the packs that can play a full game. Sorted by id; a repeated id keeps the
/// first.
pub(super) fn resolve(parsed: Vec<Pack>) -> Vec<Pack> {
    let mut seen = HashSet::new();
    let parsed: Vec<Pack> = parsed
        .into_iter()
        .filter(|pack| {
            let first = seen.insert(pack.id.clone());
            if !first {
                tracing::warn!("Finish the Lyrics pack `{}` is defined twice", pack.id);
            }
            first
        })
        .collect();
    let mut packs: Vec<Pack> = parsed
        .iter()
        .map(|pack| {
            let mut resolved = pack.clone();
            let mut ids: HashSet<String> = resolved.cards.iter().map(|c| c.id.clone()).collect();
            for include in &pack.include {
                let Some(source) = parsed.iter().find(|other| other.id == include.pack) else {
                    tracing::warn!(
                        "Finish the Lyrics pack `{}` includes unknown pack `{}`",
                        pack.id,
                        include.pack
                    );
                    continue;
                };
                let cards = source.cards.iter().filter(|card| {
                    include
                        .max_year
                        .is_none_or(|max| card.recording.year() <= max)
                });
                for card in cards {
                    if ids.insert(card.id.clone()) {
                        resolved.cards.push(card.clone());
                    }
                }
            }
            resolved
        })
        .filter(|pack| match validate(pack) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!("Finish the Lyrics pack `{}` left out: {error}", pack.id);
                false
            },
        })
        .collect();
    packs.sort_by(|a, b| a.id.cmp(&b.id));
    packs
}

/// Whether `pack` can play a full game with well-formed rounds.
pub(super) fn validate(pack: &Pack) -> Result<(), String> {
    if pack.id.is_empty() || pack.id.contains(char::is_whitespace) {
        return Err("its id must be one word".into());
    }
    if pack.rounds_per_game == 0 || pack.answer_window_seconds == 0 {
        return Err("rounds_per_game and answer_window_seconds must be above 0".into());
    }
    if pack.cards.len() < pack.rounds_per_game {
        return Err(format!(
            "it has {} card(s) for {} round(s)",
            pack.cards.len(),
            pack.rounds_per_game
        ));
    }
    let mut ids = HashSet::new();
    for card in &pack.cards {
        let fail = |why: &str| Err(format!("card `{}`: {why}", card.id));
        if !ids.insert(&card.id) {
            return fail("its id is used twice");
        }
        if !card
            .youtube_url
            .starts_with("https://www.youtube.com/watch?v=")
        {
            return fail("youtube_url must be a https://www.youtube.com/watch?v= link");
        }
        let length = card.clip_cutoff_ms.checked_sub(card.clip_start_ms);
        if !length.is_some_and(|length| (MIN_CLIP_MS..=MAX_CLIP_MS).contains(&length)) {
            return fail("the clip must run 1 to 30 seconds");
        }
        let Some(answer) = card.accepted_answers.first() else {
            return fail("it has no accepted answer");
        };
        let normalized = super::normalize(answer);
        if normalized.is_empty() || answer.encode_utf16().count() > MAX_CHOICE_LEN {
            return fail("its first answer must be 1 to 80 characters with a letter or digit");
        }
        if super::normalize(&card.song) == normalized {
            return fail("the answer gives away the song's title");
        }
        let mut options = HashSet::new();
        for distractor in &card.distractors {
            let option = super::normalize(distractor);
            if option.is_empty() || distractor.encode_utf16().count() > MAX_CHOICE_LEN {
                return fail("each distractor must be 1 to 80 characters");
            }
            if card
                .accepted_answers
                .iter()
                .any(|answer| super::normalize(answer) == option)
            {
                return fail("a distractor is an accepted answer");
            }
            if !options.insert(option) {
                return fail("two distractors are the same");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The public-domain example pack: the format's documentation.
    pub(in crate::commands::music::finish_lyrics) const EXAMPLE: &str =
        include_str!("../../../../../docs/finish-lyrics/example-pack.json");

    pub(in crate::commands::music::finish_lyrics) fn example() -> Pack {
        parse(EXAMPLE).expect("the example pack parses")
    }

    #[test]
    fn the_example_pack_is_valid() {
        validate(&example()).unwrap();
    }

    fn pack(id: &str, include: &[(&str, Option<u16>)], cards: Vec<Card>) -> Pack {
        let mut pack = example();
        pack.id = id.to_owned();
        pack.rounds_per_game = 1;
        pack.cards = cards;
        pack.include = include
            .iter()
            .map(|(pack, max_year)| Include {
                pack: (*pack).to_owned(),
                max_year: *max_year,
            })
            .collect();
        pack
    }

    fn card(id: &str, year: u16) -> Card {
        let mut card = example().cards[0].clone();
        card.id = id.to_owned();
        card.recording = Recording::Artist {
            artist: "Somebody".to_owned(),
            year,
        };
        card
    }

    #[test]
    fn includes_take_the_other_packs_own_cards_up_to_the_year() {
        let packs = resolve(vec![
            pack(
                "mix",
                &[("old", Some(1950)), ("new", None), ("gone", None)],
                vec![],
            ),
            pack("old", &[], vec![card("a", 1908), card("b", 1960)]),
            pack(
                "new",
                &[("old", None)],
                vec![card("c", 2000), card("a", 1908)],
            ),
        ]);
        let ids: Vec<&str> = packs.iter().map(|pack| pack.id.as_str()).collect();
        assert_eq!(ids, ["mix", "new", "old"], "sorted by id");
        let mix: Vec<&str> = packs[0].cards.iter().map(|c| c.id.as_str()).collect();
        // `new`'s own cards only, not what it includes; `a` once.
        assert_eq!(mix, ["a", "c"]);
        let new: Vec<&str> = packs[1].cards.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(new, ["c", "a", "b"]);
    }

    #[test]
    fn a_pack_that_cannot_fill_a_game_is_left_out() {
        let mut short = pack("short", &[], vec![card("a", 1908)]);
        short.rounds_per_game = 2;
        let packs = resolve(vec![short, pack("ok", &[], vec![card("a", 1908)])]);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].id, "ok");
    }

    #[test]
    fn a_repeated_id_keeps_the_first() {
        let packs = resolve(vec![
            pack("same", &[], vec![card("first", 1908)]),
            pack("same", &[], vec![card("second", 1908)]),
        ]);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].cards[0].id, "first");
    }

    #[test]
    fn a_bad_card_names_itself() {
        let mut bad = card("bad", 1908);
        bad.distractors[1] = bad.accepted_answers[0].clone();
        let error = validate(&pack("p", &[], vec![bad])).unwrap_err();
        assert!(error.contains("`bad`"), "{error}");
        let mut long = card("long", 1908);
        long.clip_cutoff_ms = long.clip_start_ms + 31_000;
        assert!(validate(&pack("p", &[], vec![long])).is_err());
    }

    #[test]
    fn a_folder_loads_its_json_files_and_skips_broken_ones() {
        let dir = std::env::temp_dir().join(format!("finish-lyrics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("example.json"), EXAMPLE).unwrap();
        std::fs::write(dir.join("broken.json"), "{ not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        let packs = load_dir(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].id, example().id);
        assert!(load_dir(Path::new("/nonexistent/finish-lyrics")).is_empty());
    }
}
