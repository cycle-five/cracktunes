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
const TITLE: f32 = 0.20;
/// The rest of the song's title, in brackets or after a dash. For a movement, a
/// part or a piece of a film's music it is all that tells the song apart.
const DETAIL: f32 = 0.15;
const ARTIST: f32 = 0.25;
const LENGTH: f32 = 0.25;
/// Uploaded by the artist, or by YouTube for them ("- Topic"). Worth this much
/// only of a hit that says the whole title: the artist's other songs are on the
/// same channel.
const OFFICIAL: f32 = 0.10;
/// YouTube's own order.
const RANK: f32 = 0.05;

/// Another version of the song: live, karaoke, a cover. Also a hit that leaves
/// out most of the title's detail and says something else in its place.
const OTHER_VERSION: f32 = 0.30;
/// The version asked for (live, acoustic, a remix) is not named by the hit.
const MISSING_VERSION: f32 = 0.20;
/// The hit calls itself a version, and the song does not: a re-recording.
const RERECORDED: f32 = 0.15;
/// The right audio with words over it: worth taking when nothing else is.
const LYRICS: f32 = 0.05;

/// The least a hit may score and still be taken.
const ENOUGH: f32 = 0.5;

/// How many hits down an unrecognised one may still be guessed at.
const GUESSES: usize = 3;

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

/// What may stand before "version" in a hit's title and mean the same recording.
const SAME_VERSION: &[&str] = &["album", "full", "official", "original", "single", "studio"];

/// Words that say what an upload is, not which song.
const UPLOAD_WORDS: &[&str] = &[
    "audio",
    "clip",
    "hd",
    "hq",
    "lyric",
    "lyrics",
    "mv",
    "music",
    "official",
    "officiel",
    "oficial",
    "song",
    "video",
    "visualizer",
    "visualiser",
];

/// Words that number a part, each with what it is short for.
const PART_WORDS: &[(&str, &str)] = &[
    ("act", "act"),
    ("chapter", "chapter"),
    ("mvt", "movement"),
    ("movement", "movement"),
    ("no", "no"),
    ("number", "no"),
    ("part", "part"),
    ("pt", "part"),
    ("vol", "volume"),
    ("volume", "volume"),
];

/// The names of movements that are only their tempo, shared by thousands.
const TEMPO_WORDS: &[&str] = &[
    "adagio",
    "allegretto",
    "allegro",
    "andante",
    "andantino",
    "assai",
    "brio",
    "cantabile",
    "con",
    "finale",
    "fuoco",
    "grave",
    "larghetto",
    "largo",
    "lento",
    "ma",
    "maestoso",
    "menuetto",
    "minuet",
    "moderato",
    "molto",
    "mosso",
    "moto",
    "non",
    "poco",
    "prestissimo",
    "presto",
    "rondo",
    "scherzo",
    "sostenuto",
    "spirito",
    "tanto",
    "troppo",
    "vivace",
];

/// The best of `hits` for `song` and its score, from 0 to 1. `None`: none of
/// them looks like it.
///
/// A hit of the wrong length (more than 15% off, or 3 s if that is more) is
/// never taken, and neither is one that lacks most of the title or the artist,
/// or says it is another part ("Pt. 1" for "Part 3"). A name in another script
/// cannot be compared, but one of the two has to be recognised.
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

/// The hit to take when [`best_match`] recognises none: the first of YouTube's
/// top few that is as long as `song` is (or its very first, if nobody knows how
/// long that is), and does not say that it is another part or version.
///
/// Names cannot always be compared: a title may be a translation, an artist an
/// orchestra. A top hit of the right length is better than no song.
#[must_use]
pub fn likely_match(song: &Hint, hits: &[AuxMetadata]) -> Option<usize> {
    let wanted = Wanted::of(song);
    let Some(want) = song.duration else {
        return (!hits.is_empty()).then_some(0);
    };
    hits.iter().take(GUESSES).position(|hit| {
        let named = Name::of(hit.title.as_deref().unwrap_or_default());
        known_length(hit).is_some_and(|got| want.abs_diff(got) <= tolerance(want))
            && !wanted.is_another_part(&named)
            && !wanted.is_another_version(&named)
    })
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
#[derive(Clone, Copy)]
enum Found {
    /// From 0 to 1.
    Share(f32),
    /// They are written in different scripts, so nothing can be said.
    CannotTell,
}

impl Found {
    /// What this is worth of `whole`; `None` unless most of the name is there.
    fn worth(self, whole: f32) -> Option<f32> {
        match self {
            Self::Share(share) if share <= 0.5 => None,
            Self::Share(share) => Some(whole * share),
            Self::CannotTell => Some(whole / 2.0),
        }
    }
}

/// A song, taken apart once for all the hits.
struct Wanted<'a> {
    song: &'a Hint,
    title: Name,
    /// The piece's own name in a title like `Suite bergamasque: Clair de lune`.
    piece: Option<Name>,
    detail: Vec<String>,
    artists: Vec<Name>,
    /// Every word of the song's title, artists and album: a version word among
    /// them says nothing against a hit.
    own_words: HashSet<String>,
    /// The version words of its title.
    versions: Vec<String>,
    /// The numbers its title gives its parts.
    parts: Vec<(String, u32)>,
}

impl<'a> Wanted<'a> {
    fn of(song: &'a Hint) -> Self {
        let (title, detail) = split_title(&song.title);
        let own_words = std::iter::once(&song.title)
            .chain(&song.artists)
            .chain(&song.album)
            .flat_map(|text| compared(text))
            .collect();
        // A band is often credited by its leader alone.
        let leaders = song.artists.iter().filter_map(|artist| {
            let (leader, _) = artist.split_once(" & ").or(artist.split_once(" and "))?;
            (words(leader).len() > 1).then(|| Name::of(leader))
        });
        let all_words = compared(&song.title);
        Self {
            song,
            title: Name::of(&title),
            piece: piece_of(&title),
            detail: compared(&detail)
                .into_iter()
                .filter(|w| !is_release_note(w) && !is_small_word(w))
                .collect(),
            artists: song
                .artists
                .iter()
                .map(|a| Name::of(a))
                .chain(leaders)
                .collect(),
            own_words,
            versions: all_words
                .iter()
                .filter(|w| VERSIONS.contains(&w.as_str()))
                .cloned()
                .collect(),
            parts: parts(&all_words),
        }
    }

    fn score(&self, hit: &AuxMetadata, rank: usize, hits: usize) -> Option<f32> {
        let title = hit.title.as_deref()?;
        let channel = hit.channel.as_deref().or(hit.artist.as_deref());
        let length = self.length(hit)?;

        let named = Name::of(title);
        if self.is_another_part(&named) {
            return None;
        }
        let credits = Name::of(&format!("{title} {}", channel.unwrap_or_default()));
        let found = self.title_in(&named);
        let artist = self.artist_in(&credits);
        // Half marks for each is no evidence at all.
        let recognised = matches!(found, Found::Share(_)) || matches!(artist, Found::Share(_));
        if !recognised {
            return None;
        }
        let mut score = length
            + found.worth(TITLE)?
            + artist.worth(ARTIST)?
            + RANK * (1.0 - rank as f32 / hits as f32);

        let detail = share_of(&self.detail, |w| named.has(w));
        score += DETAIL * detail;
        if channel.is_some_and(|c| self.is_the_artists(c)) {
            let title = match found {
                Found::Share(share) => share,
                Found::CannotTell => 1.0,
            };
            score += OFFICIAL * title * detail;
        }
        // A karaoke channel may leave the word out of its titles.
        let sing_along = credits.has("karaoke") && !self.own_words.contains("karaoke");
        let another = detail <= 0.5 && self.says_something_else(&named, channel);
        if self.is_another_version(&named) || sing_along || another {
            score -= OTHER_VERSION;
        }
        if self.versions.iter().any(|v| !named.has(v)) {
            score -= MISSING_VERSION;
        }
        if self.is_rerecorded(&named) {
            score -= RERECORDED;
        }
        if ["lyrics", "lyric"]
            .iter()
            .any(|l| named.has(l) && !self.own_words.contains(*l))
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

    /// The song's title in a hit's, or at least the piece's own name.
    fn title_in(&self, named: &Name) -> Found {
        let whole = self.title.found_in(named);
        if matches!(whole, Found::Share(share) if share <= 0.5) {
            let piece = self.piece.as_ref().map(|piece| piece.found_in(named));
            if let Some(Found::Share(share)) = piece {
                if share >= 1.0 {
                    return Found::Share(0.9);
                }
            }
        }
        whole
    }

    /// The best any one of the artists does. With none to look for, or none in
    /// the same script, nothing can be said.
    fn artist_in(&self, credits: &Name) -> Found {
        let mut best = None;
        for artist in &self.artists {
            match (artist.found_in(credits), best) {
                (Found::Share(share), None) => best = Some(share),
                (Found::Share(share), Some(old)) if share > old => best = Some(share),
                (Found::CannotTell, _) if self.artists.len() == 1 => return Found::CannotTell,
                _ => {},
            }
        }
        best.map_or(Found::CannotTell, Found::Share)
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

    /// The hit numbers itself as another part: `Variatio 5` for `Variatio 14`.
    fn is_another_part(&self, named: &Name) -> bool {
        let theirs = parts(&named.words);
        self.parts.iter().any(|(word, _)| {
            let of = |parts: &[(String, u32)]| -> HashSet<u32> {
                parts
                    .iter()
                    .filter(|(w, _)| w == word)
                    .map(|(_, n)| *n)
                    .collect()
            };
            let theirs = of(&theirs);
            !theirs.is_empty() && theirs.is_disjoint(&of(&self.parts))
        })
    }

    /// The hit calls itself live, a cover and so on, and the song does not.
    fn is_another_version(&self, named: &Name) -> bool {
        VERSIONS
            .iter()
            .any(|v| named.has(v) && !self.own_words.contains(*v))
    }

    /// The hit is `(2022 Version)` or `(Taylor's Version)` of a song that says
    /// nothing of the kind. An album version is the song itself.
    fn is_rerecorded(&self, named: &Name) -> bool {
        !self.own_words.contains("version")
            && named
                .words
                .windows(2)
                .any(|pair| pair[1] == "version" && !SAME_VERSION.contains(&pair[0].as_str()))
    }

    /// The hit's title has words that are neither the song's nor what any
    /// upload says of itself.
    fn says_something_else(&self, named: &Name, channel: Option<&str>) -> bool {
        let uploader: HashSet<String> = compared(channel.unwrap_or_default()).into_iter().collect();
        named.words.iter().any(|w| {
            !self.own_words.contains(w)
                && !uploader.contains(w)
                && !UPLOAD_WORDS.contains(&w.as_str())
                && !is_release_note(w)
                && !is_small_word(w)
        })
    }
}

/// A name in the form names are compared in.
struct Name {
    words: Vec<String>,
    /// The words run together: `MichaelJacksonVEVO` is Michael Jackson's, and
    /// Japanese has no spaces.
    joined: String,
    /// As it was written, for a name with no letters or digits in it.
    raw: String,
    /// It has letters outside a to z.
    foreign: bool,
}

impl Name {
    fn of(text: &str) -> Self {
        let words = compared(text);
        let joined = words.concat();
        let foreign = joined.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
        Self {
            words,
            joined,
            raw: text.trim().to_lowercase(),
            foreign,
        }
    }

    fn has(&self, word: &str) -> bool {
        self.words.iter().any(|w| w == word)
    }

    /// How much of this name `other` has.
    fn found_in(&self, other: &Self) -> Found {
        if self.words.is_empty() {
            let there = !self.raw.is_empty() && other.raw.contains(&self.raw);
            return Found::Share(if there { 1.0 } else { 0.0 });
        }
        // Two or three letters run together turn up inside other words, so a
        // short name has to be whole words: `SOS`, or `S.O.S.`.
        let long = self.joined.chars().count() >= 4 || self.foreign;
        if (long && other.joined.contains(&self.joined)) || other.spells(&self.joined) {
            return Found::Share(1.0);
        }
        let share = share_of(&self.words, |w| other.has(w));
        if share <= 0.5 && self.foreign != other.foreign {
            Found::CannotTell
        } else {
            Found::Share(share)
        }
    }

    /// Whether some words of this name, run together, are exactly `joined`.
    fn spells(&self, joined: &str) -> bool {
        (0..self.words.len()).any(|from| {
            let mut rest = joined;
            for word in &self.words[from..] {
                match rest.strip_prefix(word.as_str()) {
                    Some("") => return true,
                    Some(left) => rest = left,
                    None => return false,
                }
            }
            false
        })
    }
}

/// The share of `words` that `has`; 1 when there are none to miss.
fn share_of(words: &[String], has: impl Fn(&str) -> bool) -> f32 {
    if words.is_empty() {
        return 1.0;
    }
    words.iter().filter(|w| has(w)).count() as f32 / words.len() as f32
}

/// What follows the last colon of a title, if it is a name of its own:
/// `Clair de lune`, but not `Allegro con brio`.
fn piece_of(title: &str) -> Option<Name> {
    let (_, tail) = title.rsplit_once(':')?;
    let mut piece = Name::of(tail);
    if piece.words.first().is_some_and(|w| number(w).is_some()) {
        piece.words.remove(0);
        piece.joined = piece.words.concat();
    }
    let telling = |w: &String| !TEMPO_WORDS.contains(&w.as_str()) && !is_small_word(w);
    piece.words.iter().any(telling).then_some(piece)
}

/// [`words`], with numbered parts written one way: `part 3` for `Pt. III`.
fn compared(text: &str) -> Vec<String> {
    let mut words = words(text);
    for at in 1..words.len() {
        let part = PART_WORDS.iter().find(|(short, _)| *short == words[at - 1]);
        if let (Some((_, long)), Some(n)) = (part, number(&words[at])) {
            words[at - 1] = (*long).to_owned();
            words[at] = n.to_string();
        }
    }
    words
}

/// The numbered parts among [`compared`] words: `variatio 14`, `part 3`. A year
/// numbers nothing.
fn parts(words: &[String]) -> Vec<(String, u32)> {
    words
        .windows(2)
        .filter(|pair| !pair[0].contains(|c: char| c.is_ascii_digit()))
        .filter_map(|pair| Some((pair[0].clone(), pair[1].parse().ok()?)))
        .filter(|(_, n)| *n < 1000)
        .collect()
}

/// A number as titles write it: digits, or Roman up to twenty.
fn number(word: &str) -> Option<u32> {
    const ROMAN: &[&str] = &[
        "i", "ii", "iii", "iv", "v", "vi", "vii", "viii", "ix", "x", "xi", "xii", "xiii", "xiv",
        "xv", "xvi", "xvii", "xviii", "xix", "xx",
    ];
    word.parse().ok().or_else(|| {
        let at = ROMAN.iter().position(|r| *r == word)?;
        u32::try_from(at + 1).ok()
    })
}

fn is_small_word(word: &str) -> bool {
    matches!(word, "a" | "at" | "by" | "in" | "of" | "on" | "s" | "to")
}

/// `text` as words to compare: lower case, no accents on Latin letters, no
/// apostrophes, split at everything else that is not a letter or a digit. "the"
/// and "and" are left out, as people do.
///
/// In other scripts a mark makes another letter (`ガ` and `カ`), so it stays.
pub(crate) fn words(text: &str) -> Vec<String> {
    let mut latin = false;
    let folded: String = text
        .nfkd()
        .filter(|c| {
            if is_combining_mark(*c) {
                return !latin;
            }
            latin = c.is_ascii_alphabetic();
            !matches!(c, '\'' | '\u{2019}' | '\u{2018}' | '`')
        })
        .flat_map(char::to_lowercase)
        .nfc()
        .collect();
    folded
        .split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c))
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
        "album",
        "anniversary",
        "bonus",
        "deluxe",
        "digital",
        "edit",
        "edition",
        "explicit",
        "feat",
        "featuring",
        "from",
        "ft",
        "mix",
        "mono",
        "original",
        "radio",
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

    /// Songs told apart only by what follows the dash or the bracket.
    #[test]
    fn the_part_asked_for_beats_another_part_on_the_artists_channel() {
        let winter = "The Four Seasons - Winter in F Minor, RV. 297: I. Allegro non molto";
        assert_eq!(
            pick(
                &song(winter, "Janine Jansen", 200),
                &[
                    (
                        205,
                        "Janine Jansen",
                        "The Four Seasons - Spring in E Major: I. Allegro"
                    ),
                    (
                        201,
                        "Classics",
                        "Janine Jansen: Vivaldi Four Seasons, Winter, I. Allegro non molto"
                    ),
                ],
            ),
            Some(1)
        );
        let wall = "Another Brick in the Wall (Part 3)";
        assert_eq!(
            pick(
                &song(wall, "Pink Floyd", 75),
                &[
                    (78, "Pink Floyd", "Another Brick in the Wall, Pt. 1"),
                    (
                        75,
                        "A Fan",
                        "Pink Floyd - Another Brick In The Wall Part III"
                    ),
                ],
            ),
            Some(1)
        );
        let cantina = song("Star Wars - Cantina Band", "John Williams", 167);
        let throne = (165, "John Williams", "Star Wars - The Throne Room");
        let band = (168, "A Fan", "John Williams - Star Wars Cantina Band");
        assert_eq!(pick(&cantina, &[throne, band]), Some(1));
        assert_eq!(pick(&cantina, &[throne]), None, "another piece altogether");
        assert_eq!(
            pick(
                &song("Love Story", "Taylor Swift", 236),
                &[
                    (
                        237,
                        "Taylor Swift",
                        "Taylor Swift - Love Story (Taylor’s Version)"
                    ),
                    (236, "A Fan", "Taylor Swift - Love Story"),
                ],
            ),
            Some(1)
        );
        let goldberg = "Goldberg Variations, BWV 988: Variatio 14 a 2 Clav.";
        let fifth = (
            60,
            "Glenn Gould",
            "Goldberg Variations, BWV 988: Variatio 5 a 1 ovvero 2 Clav.",
        );
        assert_eq!(pick(&song(goldberg, "Glenn Gould", 60), &[fifth]), None);
    }

    /// What a source adds to a title need not be in YouTube's.
    #[test]
    fn a_plain_title_is_still_the_song() {
        for (title, artist, secs, hit) in [
            (
                "My Heart Will Go On - Love Theme from \"Titanic\"",
                "Céline Dion",
                280,
                (
                    281,
                    "CelineDionVEVO",
                    "Céline Dion - My Heart Will Go On (Official HD Video)",
                ),
            ),
            (
                "Bohemian Rhapsody - Remastered 2011",
                "Queen",
                354,
                (355, "Queen Official", "Bohemian Rhapsody"),
            ),
            (
                "One More Time - Radio Edit",
                "Daft Punk",
                235,
                (
                    236,
                    "Daft Punk",
                    "Daft Punk - One More Time (Official Video)",
                ),
            ),
            (
                "Red Right Hand",
                "Nick Cave & The Bad Seeds",
                370,
                (371, "A Fan", "Nick Cave - Red Right Hand"),
            ),
        ] {
            assert_eq!(pick(&song(title, artist, secs), &[hit]), Some(0), "{title}");
        }
    }

    #[test]
    fn something_must_say_that_a_hit_is_the_song() {
        for (title, artist, hit) in [
            (
                "群青日和",
                "東京事変",
                (200, "Lofi Girl", "chill beats to study to"),
            ),
            (
                "Harbour Lights",
                "Small Band",
                (200, "Кухня", "Как приготовить борщ"),
            ),
            (
                "Love Me",
                "Kid Cudi",
                (200, "Kid Rock", "Kid Rock - Love Story"),
            ),
            (
                "Love Story",
                "Taylor Swift",
                (200, "Taylor Swift", "Love You More"),
            ),
            ("🪐", "Coldplay", (200, "Coldplay", "Coldplay - Yellow")),
        ] {
            assert_eq!(pick(&song(title, artist, 200), &[hit]), None, "{title}");
        }
        let planet = song("🪐", "Coldplay", 53);
        assert_eq!(pick(&planet, &[(53, "Coldplay", "Coldplay - 🪐")]), Some(0));
    }

    #[test]
    fn a_piece_is_known_by_its_own_name_and_initials_by_their_letters() {
        let clair = song(
            "Suite bergamasque, L. 75: III. Clair de lune",
            "Claude Debussy",
            290,
        );
        let of = [
            (310, "Rousseau", "Debussy - Clair de Lune"),
            (294, "Classics", "Clair de Lune - Claude Debussy"),
        ];
        assert_eq!(pick(&clair, &of), Some(1));
        for (want, title) in [("S.O.S.", "SOS"), ("SOS", "S.O.S.")] {
            let of = [(230, "Somebody", "ABBA - Fernando"), (203, "ABBA", title)];
            assert_eq!(pick(&song(want, "ABBA", 203), &of), Some(1), "{want}");
        }
        // A tempo is no name.
        let fifth = song("Symphony No. 5 in C Minor: I. Allegro con brio", "WDR", 440);
        let of = [(441, "WDR", "Symphony No. 3 in E-flat: I. Allegro con brio")];
        assert_eq!(pick(&fifth, &of), None);
    }

    /// `ガラス` (glass) is not `カラス` (crow).
    #[test]
    fn only_latin_accents_are_dropped() {
        assert_eq!(words("Édith ÇA ñ"), ["edith", "ca", "n"]);
        assert_ne!(words("ガラス"), words("カラス"));
        assert_ne!(words("दिल"), words("दाल"));
        assert_eq!(words("ガラス"), ["ガラス"], "one word, in one form");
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
    fn an_unrecognised_hit_is_taken_only_if_its_length_agrees() {
        let song = song("Symphony No. 5: I", "Berliner Philharmoniker", 440);
        let of = |secs| hits(&[(secs, "Classics", "Beethoven 5th, first movement")]);
        assert_eq!(best_match(&song, &of(441)), None);
        assert_eq!(likely_match(&song, &of(441)), Some(0));
        assert_eq!(likely_match(&song, &of(480)), None);
        assert_eq!(likely_match(&song, &of(0)), None, "a live stream");
        assert_eq!(likely_match(&song, &[]), None);
        // The first hits are as likely as the first one, but not in any version.
        let with = |second| hits(&[(700, "a", "a"), second, (440, "c", "c")]);
        assert_eq!(likely_match(&song, &with((441, "b", "b"))), Some(1));
        assert_eq!(likely_match(&song, &with((441, "b", "b (live)"))), Some(2));
        let late = hits(&[(1, "", "a"), (1, "", "b"), (1, "", "c"), (440, "", "d")]);
        assert_eq!(likely_match(&song, &late), None, "too far down to guess at");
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
