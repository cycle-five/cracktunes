//! Which of a search's hits is the song that was asked for.
//!
//! YouTube's first hit for a song is often its music video, a live recording or
//! a lyric video. The source the song came from says how long it is and who
//! made it, and that is enough to tell most of those apart.

use crate::Hint;
use songbird::input::AuxMetadata;
use std::{collections::HashSet, time::Duration};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization as _};

/// What each sign is worth. They add up to 1, a hit with nothing against it.
const TITLE: f32 = 0.30;
/// The rest of the song's title: what is in brackets or after a dash.
const DETAIL: f32 = 0.05;
const ARTIST: f32 = 0.25;
const LENGTH: f32 = 0.25;
/// Uploaded by the artist, or by YouTube for them ("- Topic").
const OFFICIAL: f32 = 0.10;
/// YouTube's own order.
const RANK: f32 = 0.05;

/// Another version of the song: live, karaoke, a cover.
const OTHER_VERSION: f32 = 0.30;
/// The version asked for (live, acoustic, a remix) is not named by the hit.
const MISSING_VERSION: f32 = 0.20;
/// The right audio with words over it: worth taking when nothing else is.
const LYRICS: f32 = 0.05;

/// The least a hit may score and still be taken.
const ENOUGH: f32 = 0.5;

/// Words that name another version of a song when its own title has none of
/// them. Compared as [`words`] leaves them.
const VERSIONS: &[&str] = &[
    "8d",
    "acoustic",
    "cover",
    "covered",
    "covers",
    "demo",
    "hour",
    "hours",
    "hr",
    "instrumental",
    "karaoke",
    "live",
    "mashup",
    "medley",
    "nightcore",
    "parody",
    "perform",
    "performance",
    "performing",
    "performs",
    "reaction",
    "remix",
    "reverb",
    "session",
    "sessions",
    "slowed",
    "sped",
    "trailer",
    "tutorial",
    "unplugged",
];

/// The best of `hits` for `song` and its score, from 0 to 1. `None`: none of
/// them looks like it.
///
/// A hit of the wrong length (more than 15% off, or 3 s if that is more) is
/// never taken, and neither is one that names neither the title nor the artist.
#[must_use]
pub fn best_match(song: &Hint, hits: &[AuxMetadata]) -> Option<(usize, f32)> {
    let wanted = Wanted::of(song);
    hits.iter()
        .enumerate()
        .filter_map(|(rank, hit)| Some((rank, wanted.score(hit, rank, hits.len())?)))
        .filter(|(_, score)| *score >= ENOUGH)
        // The first of equals: YouTube's order decides a tie.
        .reduce(|best, next| if next.1 > best.1 { next } else { best })
}

/// The hit to take when [`best_match`] recognises none: YouTube's first, if it
/// is as long as `song` is (or nobody knows how long that is).
///
/// Names cannot always be compared: a title may be a translation, an artist an
/// orchestra. A first hit of the right length is better than no song.
#[must_use]
pub fn likely_match(song: &Hint, hits: &[AuxMetadata]) -> Option<usize> {
    let first = hits.first()?;
    let agrees = match (song.duration, known_length(first)) {
        (None, _) => true,
        (Some(want), Some(got)) => want.abs_diff(got) <= tolerance(want),
        (Some(_), None) => false,
    };
    agrees.then_some(0)
}

/// How far off a length may be and still count as the same recording.
fn tolerance(want: Duration) -> Duration {
    want.mul_f32(0.05).max(Duration::from_secs(3))
}

/// A hit's length; a live stream says it is zero.
fn known_length(hit: &AuxMetadata) -> Option<Duration> {
    hit.duration.filter(|d| !d.is_zero())
}

/// How well one name is found in another.
enum Found {
    /// From 0 to 1.
    Share(f32),
    /// They are written in different scripts, so nothing can be said.
    CannotTell,
}

impl Found {
    /// What this is worth of `whole`; `None` when most of the name is missing.
    fn worth(self, whole: f32) -> Option<f32> {
        match self {
            Self::Share(share) if share < 0.5 => None,
            Self::Share(share) => Some(whole * share),
            Self::CannotTell => Some(whole / 2.0),
        }
    }
}

/// A song, taken apart once for all the hits.
struct Wanted<'a> {
    song: &'a Hint,
    title: Name,
    detail: Vec<String>,
    artists: Vec<Name>,
    /// Every word of the song's title, artists and album: a version word among
    /// them says nothing against a hit.
    own_words: HashSet<String>,
    /// The version words of its title.
    versions: Vec<String>,
}

impl<'a> Wanted<'a> {
    fn of(song: &'a Hint) -> Self {
        let (title, detail) = split_title(&song.title);
        let own_words = std::iter::once(&song.title)
            .chain(&song.artists)
            .chain(&song.album)
            .flat_map(|text| words(text))
            .collect();
        Self {
            song,
            title: Name::of(&title),
            detail: words(&detail)
                .into_iter()
                .filter(|w| !is_release_note(w))
                .collect(),
            artists: song.artists.iter().map(|a| Name::of(a)).collect(),
            own_words,
            versions: words(&song.title)
                .into_iter()
                .filter(|w| VERSIONS.contains(&w.as_str()))
                .collect(),
        }
    }

    fn score(&self, hit: &AuxMetadata, rank: usize, hits: usize) -> Option<f32> {
        let title = hit.title.as_deref()?;
        let channel = hit.channel.as_deref().or(hit.artist.as_deref());
        let length = self.length(hit)?;

        let named = Name::of(title);
        let credits = Name::of(&format!("{title} {}", channel.unwrap_or_default()));
        let mut score = length
            + self.title.found_in(&named).worth(TITLE)?
            + self.artist_in(&credits)?
            + RANK * (1.0 - rank as f32 / hits as f32);

        let said: HashSet<&str> = named.words.iter().map(String::as_str).collect();
        score += DETAIL * share_of(&self.detail, |w| said.contains(w));
        if channel.is_some_and(|c| self.is_the_artists(c)) {
            score += OFFICIAL;
        }
        let another = VERSIONS
            .iter()
            .any(|v| said.contains(v) && !self.own_words.contains(*v));
        // A karaoke channel may leave the word out of its titles.
        let sing_along =
            credits.words.iter().any(|w| w == "karaoke") && !self.own_words.contains("karaoke");
        if another || sing_along {
            score -= OTHER_VERSION;
        }
        if self.versions.iter().any(|v| !said.contains(v.as_str())) {
            score -= MISSING_VERSION;
        }
        if ["lyrics", "lyric"]
            .iter()
            .any(|l| said.contains(l) && !self.own_words.contains(*l))
        {
            score -= LYRICS;
        }
        Some(score.clamp(0.0, 1.0))
    }

    /// `None`: too far off to be the same recording.
    fn length(&self, hit: &AuxMetadata) -> Option<f32> {
        let (Some(want), Some(got)) = (self.song.duration, known_length(hit)) else {
            return Some(LENGTH / 2.0);
        };
        let near = tolerance(want).as_secs_f32();
        let far = (want.as_secs_f32() * 0.15).max(near);
        let off = want.abs_diff(got).as_secs_f32();
        if off <= near {
            // The same recording, give or take silence at its ends: worth less
            // than a place in YouTube's order.
            Some(LENGTH * (1.0 - 0.1 * off / near))
        } else if off <= far {
            Some(LENGTH * 0.9 * (far - off) / (far - near))
        } else {
            None
        }
    }

    /// The best any one of the artists does.
    fn artist_in(&self, credits: &Name) -> Option<f32> {
        if self.artists.is_empty() {
            return Some(ARTIST / 2.0);
        }
        self.artists
            .iter()
            .filter_map(|artist| artist.found_in(credits).worth(ARTIST))
            .reduce(f32::max)
    }

    /// Whether `channel` is one of the artists' own, or YouTube's for them.
    fn is_the_artists(&self, channel: &str) -> bool {
        const DRESSING: &[&str] = &[
            "band", "channel", "music", "official", "officiel", "oficial", "topic", "tv", "vevo",
        ];
        let name: String = words(channel)
            .into_iter()
            .filter(|w| !DRESSING.contains(&w.as_str()))
            .collect();
        let name = name.strip_suffix("vevo").unwrap_or(&name);
        !name.is_empty() && self.artists.iter().any(|a| a.joined == name)
    }
}

/// A name in the form names are compared in.
struct Name {
    words: Vec<String>,
    /// The words run together: `MichaelJacksonVEVO` is Michael Jackson's, and
    /// Japanese has no spaces.
    joined: String,
    /// It has letters outside a to z.
    foreign: bool,
}

impl Name {
    fn of(text: &str) -> Self {
        let words = words(text);
        let joined = words.concat();
        let foreign = joined.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
        Self {
            words,
            joined,
            foreign,
        }
    }

    /// How much of this name `other` has.
    fn found_in(&self, other: &Self) -> Found {
        if self.words.is_empty() {
            return Found::CannotTell;
        }
        let share = share_of(&self.words, |w| other.words.iter().any(|o| o == w));
        // Two or three letters run together turn up inside other words.
        let long = self.joined.chars().count() >= 4 || self.foreign;
        if long && other.joined.contains(&self.joined) {
            Found::Share(1.0)
        } else if share < 0.5 && self.foreign != other.foreign {
            Found::CannotTell
        } else {
            Found::Share(share)
        }
    }
}

/// The share of `words` that `has`; 1 when there are none to miss.
fn share_of(words: &[String], has: impl Fn(&str) -> bool) -> f32 {
    if words.is_empty() {
        return 1.0;
    }
    words.iter().filter(|w| has(w)).count() as f32 / words.len() as f32
}

/// `text` as words to compare: lower case, no accents, no apostrophes, split
/// at everything else that is not a letter or a digit. "the" and "and" are
/// left out, as people do.
pub(crate) fn words(text: &str) -> Vec<String> {
    let folded: String = text
        .nfkd()
        .filter(|c| !is_combining_mark(*c) && !matches!(c, '\'' | '\u{2019}' | '\u{2018}' | '`'))
        .flat_map(char::to_lowercase)
        .collect();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !matches!(*w, "" | "the" | "and"))
        .map(str::to_owned)
        .collect()
}

/// A title's name, and what it says besides: `Creep`, `Acoustic` for
/// `Creep - Acoustic`; `bad guy`, `with Justin Bieber` for the bracketed form.
/// A title that is all one or the other is all name.
fn split_title(title: &str) -> (String, String) {
    let (head, tail) = title.split_once(" - ").unwrap_or((title, ""));
    let (mut name, mut detail) = (String::new(), String::new());
    let mut depth = 0_usize;
    for c in head.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            c if depth > 0 => {
                detail.push(c);
                continue;
            },
            c => {
                name.push(c);
                continue;
            },
        }
        // The bracket parts words on both sides of it.
        name.push(' ');
        detail.push(' ');
    }
    if words(&name).is_empty() {
        return (title.to_owned(), String::new());
    }
    (name, format!("{detail} {tail}"))
}

/// A word of a title's detail that YouTube's title has no reason to repeat.
fn is_release_note(word: &str) -> bool {
    const NOTES: &[&str] = &[
        "bonus",
        "digital",
        "edit",
        "feat",
        "featuring",
        "from",
        "ft",
        "mono",
        "original",
        "remaster",
        "remastered",
        "single",
        "stereo",
        "track",
        "version",
        "with",
    ];
    NOTES.contains(&word) || (word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, artist: &str, secs: u64) -> Hint {
        Hint {
            title: title.into(),
            artists: vec![artist.into()],
            duration: Some(Duration::from_secs(secs)),
            ..Hint::default()
        }
    }

    fn hits(of: &[(u64, &str, &str)]) -> Vec<AuxMetadata> {
        of.iter()
            .map(|(secs, channel, title)| AuxMetadata {
                title: Some((*title).to_owned()),
                channel: Some((*channel).to_owned()),
                duration: Some(Duration::from_secs(*secs)),
                ..AuxMetadata::default()
            })
            .collect()
    }

    fn pick(song: &Hint, of: &[(u64, &str, &str)]) -> Option<usize> {
        best_match(song, &hits(of)).map(|(index, _)| index)
    }

    /// Real searches, 2026-12-25, in YouTube's order.
    #[test]
    fn the_studio_recording_beats_a_first_hit_of_another_length() {
        assert_eq!(
            pick(
                &song("Thriller", "Michael Jackson", 358),
                &[
                    (
                        202,
                        "Michael Jackson",
                        "Michael Jackson - Thriller (Official Video - Shortened Version)"
                    ),
                    (
                        822,
                        "Michael Jackson",
                        "Michael Jackson - Thriller (Official 4K Video)"
                    ),
                    (358, "LyricLandia", "Michael Jackson - Thriller (Lyrics)"),
                    (358, "Michael Jackson", "Thriller"),
                    (358, "Sccuderia", "Michael Jackson - Thriller - Thriller"),
                ],
            ),
            Some(3)
        );
        assert_eq!(
            pick(
                &song("Teardrop", "Massive Attack", 327),
                &[
                    (
                        285,
                        "Massive Attack",
                        "Massive Attack - Teardrop (Official Video)"
                    ),
                    (331, "Massive Attack", "Teardrop"),
                    (
                        230,
                        "triple j",
                        "AURORA covers Massive Attack 'Teardrop' for Like A Version"
                    ),
                    (331, "Hal Jam", "Massive Attack - Teardrop (karaoke)"),
                ],
            ),
            Some(1)
        );
        assert_eq!(
            pick(
                &song("Creep", "Radiohead", 238),
                &[
                    (239, "Passionate ", "Creep - Radiohead (Lyrics)"),
                    (237, "Radiohead", "Radiohead - Creep"),
                    (241, "LyricsZone", "Radiohead - Creep (Lyrics)"),
                    (258, "Sing King", "Radiohead - Creep (Karaoke Version)"),
                ],
            ),
            Some(1)
        );
    }

    #[test]
    fn a_good_first_hit_stays_first() {
        let queen = song("Bohemian Rhapsody - Remastered 2011", "Queen", 354);
        assert_eq!(
            pick(
                &queen,
                &[
                    (
                        360,
                        "Queen Official",
                        "Queen – Bohemian Rhapsody (Official Video Remastered)"
                    ),
                    (
                        165,
                        "Live Aid and Queen Official",
                        "Queen - Bohemian Rhapsody (Live Aid 1985)"
                    ),
                    (355, "Queen Official", "Bohemian Rhapsody"),
                    (355, "ecsl", "Queen - Bohemian Rhapsody (with lyrics)"),
                ],
            ),
            Some(0)
        );
        assert_eq!(
            pick(
                &song("Allentown", "Billy Joel", 230),
                &[
                    (226, "Billy Joel", "Billy Joel - Allentown (Official Video)"),
                    (234, "Billy Joel", "Billy Joel - Allentown (Audio)"),
                    (
                        229,
                        "Billy Joel",
                        "Billy Joel - Allentown (Live from Long Island)"
                    ),
                ],
            ),
            Some(0)
        );
    }

    /// Its first hit is 20 s longer than the album's, and a re-recording is
    /// closer: YouTube's order wins between two of nearly the right length.
    #[test]
    fn a_rerecording_does_not_win_on_a_few_seconds() {
        assert_eq!(
            pick(
                &song("November Rain", "Guns N' Roses", 537),
                &[
                    (557, "Guns N' Roses", "Guns N' Roses - November Rain"),
                    (538, "RockHype", "Guns N' Roses - November Rain"),
                    (541, "Melodic Soul Music", "Guns N` Roses   November rain"),
                    (
                        553,
                        "Guns N' Roses",
                        "Guns N' Roses - November Rain (2022 Version)"
                    ),
                    (536, "Guns N' Roses", "November Rain (2022 Version)"),
                ],
            ),
            Some(0)
        );
    }

    /// A live recording is often as long as the studio one, on the artist's
    /// own channel.
    #[test]
    fn a_live_version_loses_unless_it_was_asked_for() {
        let of = [
            (
                229,
                "Billy Joel",
                "Billy Joel - Allentown (Live from Long Island)",
            ),
            (229, "Vicki Smith", "Billy Joel - Allentown (W/Lyrics)"),
        ];
        assert_eq!(pick(&song("Allentown", "Billy Joel", 230), &of), Some(1));
        let live = song("Allentown - Live from Long Island", "Billy Joel", 230);
        assert_eq!(pick(&live, &of), Some(0));
        // A song from a live album need not say so in its title.
        let mut on_live_album = song("Allentown", "Billy Joel", 230);
        on_live_album.album = Some("Live from Long Island".into());
        assert_eq!(pick(&on_live_album, &of), Some(0));
        // "Live" is part of this one's name.
        assert_eq!(
            pick(
                &song("Live Forever", "Oasis", 276),
                &[
                    (277, "Oasis", "Oasis - Live Forever (Official Video)"),
                    (277, "Somebody", "Oasis - Live Forever (Lyrics)"),
                ],
            ),
            Some(0)
        );
    }

    #[test]
    fn a_karaoke_channel_loses_even_when_its_title_does_not_say_so() {
        let of = [
            (238, "J -KARAOKE", "Radiohead - Creep"),
            (240, "Luis Fernando Flores", "Radiohead - Creep (Audio)"),
        ];
        assert_eq!(pick(&song("Creep", "Radiohead", 238), &of), Some(1));
    }

    /// Only a live version is to be had: better than nothing.
    #[test]
    fn another_version_is_taken_when_it_is_all_there_is() {
        let of = [(229, "Billy Joel", "Billy Joel - Allentown (Live)")];
        assert_eq!(pick(&song("Allentown", "Billy Joel", 230), &of), Some(0));
    }

    #[test]
    fn the_right_length_alone_is_not_the_song() {
        let home = song("Home", "Somebody Small", 220);
        let of = [
            (
                221,
                "Michael Bublé",
                "Michael Bublé - Home (Official Video)",
            ),
            (221, "Somebody Small", "Somebody Small - Other Song"),
        ];
        assert_eq!(pick(&home, &of), None);
    }

    #[test]
    fn a_length_is_judged_against_the_songs_own() {
        let of = |secs| [(secs, "Queen Official", "Bohemian Rhapsody")];
        let queen = song("Bohemian Rhapsody", "Queen", 400);
        assert_eq!(pick(&queen, &of(459)), Some(0), "just inside 15%");
        assert_eq!(pick(&queen, &of(461)), None, "just outside");
        assert_eq!(pick(&queen, &of(339)), None, "too short");
        // A few seconds is a lot of a short song, and nothing to hear.
        let short = song("Her Majesty", "The Beatles", 15);
        let of = |secs| [(secs, "The Beatles", "Her Majesty")];
        assert_eq!(pick(&short, &of(18)), Some(0));
        assert_eq!(pick(&short, &of(19)), None);
    }

    #[test]
    fn a_length_nobody_gave_does_not_rule_a_hit_out() {
        let mut unknown = song("Creep", "Radiohead", 0);
        unknown.duration = None;
        let of = [(237, "Radiohead", "Radiohead - Creep")];
        assert_eq!(pick(&unknown, &of), Some(0));
        // A live stream's length reads as zero.
        let stream = [(0, "Radiohead", "Radiohead - Creep")];
        assert_eq!(pick(&song("Creep", "Radiohead", 238), &stream), Some(0));
    }

    #[test]
    fn accents_case_and_punctuation_do_not_hide_a_name() {
        for (want, hit) in [
            (
                song("La Vie en rose", "Édith Piaf", 187),
                (188, "Edith Piaf Officiel", "La Vie En Rose"),
            ),
            (
                song("November Rain", "Guns N' Roses", 537),
                (541, "Melodic Soul Music", "Guns N` Roses   November rain"),
            ),
            (
                song("Thriller", "Michael Jackson", 358),
                (358, "michaeljacksonVEVO", "Thriller"),
            ),
            (
                song("(I Can't Get No) Satisfaction", "The Rolling Stones", 222),
                (
                    223,
                    "ABKCOVEVO",
                    "Rolling Stones - I Cant Get No Satisfaction",
                ),
            ),
            (
                song("Bad Guy (with Justin Bieber)", "Billie Eilish", 194),
                (
                    195,
                    "Billie Eilish",
                    "Billie Eilish - bad guy (with Justin Bieber) [Audio]",
                ),
            ),
        ] {
            assert_eq!(pick(&want, &[hit]), Some(0), "{want:?}");
        }
    }

    /// Japanese songs come with a title in either script.
    #[test]
    fn a_title_in_another_script_is_not_held_against_a_hit() {
        let idol = song("Idol", "YOASOBI", 213);
        let video = (
            226,
            "YOASOBI and Echoes",
            "YOASOBI「アイドル」 Official Music Video",
        );
        assert_eq!(pick(&idol, &[video]), Some(0));
        let both = (
            214,
            "mimanimi",
            "YOASOBI - Idol「アイドル」Lyrics Video [Kan/Rom/Eng]",
        );
        assert_eq!(pick(&idol, &[video, both]), Some(1), "it says the title");
        // The same script and another title is another song.
        let native = song("アイドル", "YOASOBI", 213);
        let other = (214, "YOASOBI", "YOASOBI「夜に駆ける」");
        assert_eq!(pick(&native, &[other, video]), Some(1));
    }

    #[test]
    fn a_version_in_the_title_is_looked_for() {
        let of = [
            (237, "Taylor Swift", "Taylor Swift - Love Story"),
            (
                237,
                "Taylor Swift",
                "Taylor Swift - Love Story (Taylor’s Version)",
            ),
        ];
        let rerecorded = song("Love Story (Taylor's Version)", "Taylor Swift", 236);
        assert_eq!(pick(&rerecorded, &of), Some(1));
        assert_eq!(pick(&song("Love Story", "Taylor Swift", 236), &of), Some(0));

        let of = [
            (240, "Radiohead", "Radiohead - Creep"),
            (240, "Radiohead", "Creep (Acoustic)"),
        ];
        let acoustic = song("Creep - Acoustic", "Radiohead", 240);
        assert_eq!(pick(&acoustic, &of), Some(1));
    }

    #[test]
    fn scores_run_from_nothing_to_one() {
        let queen = song("Bohemian Rhapsody", "Queen", 355);
        let (_, score) = best_match(
            &queen,
            &hits(&[(355, "Queen Official", "Queen - Bohemian Rhapsody")]),
        )
        .unwrap();
        assert!((score - 1.0).abs() < 1e-4, "{score}");
    }

    #[test]
    fn an_unrecognised_first_hit_is_taken_only_if_its_length_agrees() {
        let song = song("Symphony No. 5: I", "Berliner Philharmoniker", 440);
        let of = |secs| hits(&[(secs, "Classics", "Beethoven 5th, first movement")]);
        assert_eq!(best_match(&song, &of(441)), None);
        assert_eq!(likely_match(&song, &of(441)), Some(0));
        assert_eq!(likely_match(&song, &of(480)), None);
        assert_eq!(likely_match(&song, &of(0)), None, "a live stream");
        assert_eq!(likely_match(&song, &[]), None);
        let unknown = Hint {
            duration: None,
            ..song
        };
        assert_eq!(likely_match(&unknown, &of(480)), Some(0));
    }

    #[test]
    fn a_hit_with_no_title_is_passed_over() {
        let creep = song("Creep", "Radiohead", 238);
        let mut of = hits(&[(238, "Radiohead", "x"), (238, "Radiohead", "Creep")]);
        of[0].title = None;
        assert_eq!(best_match(&creep, &of).map(|(i, _)| i), Some(1));
    }
}
