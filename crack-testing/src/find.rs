//! Finding the video for a song known only by name: rusty_ytdl's hits, then
//! yt-dlp's if none of those will do. Each is asked once.

use crack_metrics::{MatchGrade, MatchVia};
use crack_types::{
    matching::{best_match, likely_match},
    or_ask_ytdlp, AuxMetadata, Error, Hint, TrackResolveError,
};
use std::{fmt::Display, future::Future};

/// How many hits a search asks for. One page of results holds more than this,
/// so asking for ten costs no more than asking for one.
pub(crate) const HITS: usize = 10;

/// How a video was picked for a song.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Matched {
    /// Which search found it.
    pub via: MatchVia,
    /// How sure the pick is.
    pub grade: MatchGrade,
}

/// The video a search picked for a song.
#[derive(Debug, Clone)]
pub struct SongMatch {
    pub url: String,
    pub metadata: AuxMetadata,
    pub how: Matched,
    /// How well it fits, from 0 to 1, when it was recognised: see
    /// [`best_match`].
    pub score: Option<f32>,
}

impl SongMatch {
    /// `None`: the hit has no link, so there is nothing to play.
    fn of(hit: &AuxMetadata, how: Matched, score: Option<f32>) -> Option<Self> {
        Some(Self {
            url: hit.source_url.clone()?,
            metadata: hit.clone(),
            how,
            score,
        })
    }
}

/// The hits that can be played, in YouTube's order.
fn playable(hits: Vec<AuxMetadata>) -> Vec<AuxMetadata> {
    hits.into_iter()
        .filter(|hit| hit.source_url.is_some())
        .collect()
}

/// The hit that is recognisably `song`.
#[must_use]
pub fn recognised(song: &Hint, hits: &[AuxMetadata], via: MatchVia) -> Option<SongMatch> {
    let (index, score) = best_match(song, hits)?;
    crack_metrics::match_scored(via, score);
    let grade = MatchGrade::of(Some(score));
    SongMatch::of(&hits[index], Matched { via, grade }, Some(score))
}

/// The hit that may be `song`, when none is recognisable.
#[must_use]
pub fn guessed(song: &Hint, hits: &[AuxMetadata], via: MatchVia) -> Option<SongMatch> {
    let index = likely_match(song, hits)?;
    let grade = MatchGrade::of(None);
    SongMatch::of(&hits[index], Matched { via, grade }, None)
}

/// The first hit that can be played, for words there is nothing to compare
/// with.
#[must_use]
pub fn first(hits: &[AuxMetadata], via: MatchVia) -> Option<SongMatch> {
    let grade = MatchGrade::Words;
    hits.iter()
        .find_map(|hit| SongMatch::of(hit, Matched { via, grade }, None))
}

/// The video for `song`, from rusty_ytdl's answer or else `ytdlp`'s.
///
/// A hit that is recognisably the song wins, whichever search has it. Failing
/// that, a first hit of the right length does.
///
/// # Errors
/// Neither search has a hit that will do: yt-dlp's reason, if it failed.
pub(crate) async fn song<F, Fut>(
    song: &Hint,
    rusty: Result<Vec<AuxMetadata>, Error>,
    ytdlp: F,
) -> Result<SongMatch, Error>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<AuxMetadata>, Error>>,
{
    let mut guess = None;
    let rusty = rusty.map(|hits| {
        let hits = playable(hits);
        let found = recognised(song, &hits, MatchVia::Rusty);
        guess = guessed(song, &hits, MatchVia::Rusty);
        found
    });
    or_ask_ytdlp(&song.search_text(), rusty, || async {
        let hits = match (ytdlp().await, &guess) {
            (Ok(hits), _) => playable(hits),
            (Err(e), None) => return Err(e),
            (Err(e), Some(_)) => {
                tracing::warn!("yt-dlp could not search either: {e}");
                Vec::new()
            },
        };
        recognised(song, &hits, MatchVia::Ytdlp)
            .or(guess)
            .or_else(|| guessed(song, &hits, MatchVia::Ytdlp))
            .ok_or_else(|| TrackResolveError::NotFound.into())
    })
    .await
}

/// The video for some words a person typed: YouTube's first hit. They say what
/// they want better than any scoring of ours could, "live" and "lyrics"
/// included.
///
/// # Errors
/// Neither search has a hit: yt-dlp's reason, if it failed.
pub(crate) async fn words<E, F, Fut>(
    words: &str,
    rusty: Result<Vec<AuxMetadata>, E>,
    ytdlp: F,
) -> Result<SongMatch, Error>
where
    E: Display,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<AuxMetadata>, Error>>,
{
    let rusty = rusty.map(|hits| first(&hits, MatchVia::Rusty));
    or_ask_ytdlp(words, rusty, || async {
        first(&ytdlp().await?, MatchVia::Ytdlp).ok_or_else(|| TrackResolveError::NotFound.into())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crack_metrics::{names, testing::capture};
    use std::time::Duration;

    fn creep() -> Hint {
        Hint {
            title: "Creep".into(),
            artists: vec!["Radiohead".into()],
            duration: Some(Duration::from_secs(238)),
            ..Hint::default()
        }
    }

    /// A hit on Radiohead's channel, whose link ends in its title.
    fn hit(title: &str, secs: u64) -> AuxMetadata {
        AuxMetadata {
            title: Some(title.to_owned()),
            channel: Some("Radiohead".to_owned()),
            duration: Some(Duration::from_secs(secs)),
            source_url: Some(format!("https://www.youtube.com/watch?v={title}")),
            ..AuxMetadata::default()
        }
    }

    type Answer = Result<Vec<AuxMetadata>, Error>;

    /// What `find` makes of the two answers: title, how, and whether yt-dlp was
    /// asked.
    async fn found(rusty: Answer, ytdlp: Answer) -> (Result<(String, Matched), String>, bool) {
        let mut asked = false;
        let result = song(&creep(), rusty, || {
            asked = true;
            async { ytdlp }
        })
        .await;
        let result = result
            .map(|m| (m.metadata.title.unwrap_or_default(), m.how))
            .map_err(|e| e.to_string());
        (result, asked)
    }

    const fn how(via: MatchVia, grade: MatchGrade) -> Matched {
        Matched { via, grade }
    }

    #[tokio::test]
    async fn the_songs_own_recording_is_picked_and_yt_dlp_left_alone() {
        let hits = vec![hit("Creep (Live)", 238), hit("Creep", 237)];
        let (found, asked) = found(Ok(hits), Err("not asked".into())).await;
        let strong = how(MatchVia::Rusty, MatchGrade::Strong);
        assert_eq!(found, Ok(("Creep".to_owned(), strong)));
        assert!(!asked);
    }

    #[tokio::test]
    async fn another_version_is_a_fair_match() {
        let (found, _) = found(Ok(vec![hit("Creep (Live)", 238)]), Err("x".into())).await;
        let fair = how(MatchVia::Rusty, MatchGrade::Fair);
        assert_eq!(found, Ok(("Creep (Live)".to_owned(), fair)));
    }

    #[tokio::test]
    async fn yt_dlp_is_asked_when_rusty_has_nothing_that_will_do() {
        for rusty in [
            Err("youtube changed".into()),
            Ok(Vec::new()),
            Ok(vec![hit("Creep", 600)]),
        ] {
            let (found, asked) = found(rusty, Ok(vec![hit("Creep", 238)])).await;
            assert!(asked);
            let strong = how(MatchVia::Ytdlp, MatchGrade::Strong);
            assert_eq!(found, Ok(("Creep".to_owned(), strong)));
        }
    }

    /// The names do not match but the length does: a guess, and only once
    /// yt-dlp has had its say.
    #[tokio::test]
    async fn a_guess_gives_way_to_a_match_from_yt_dlp_and_not_to_its_failure() {
        let unlike = || Ok(vec![hit("Kriechen", 238)]);
        let (won, asked) = found(unlike(), Ok(vec![hit("Creep", 238)])).await;
        assert!(asked);
        assert_eq!(won.unwrap().0, "Creep");
        let guess = Ok((
            "Kriechen".to_owned(),
            how(MatchVia::Rusty, MatchGrade::Guess),
        ));
        assert_eq!(found(unlike(), Ok(Vec::new())).await.0, guess);
        assert_eq!(found(unlike(), Err("down".into())).await.0, guess);
    }

    #[tokio::test]
    async fn a_song_nobody_has_is_not_found() {
        let (missing, _) = found(Ok(Vec::new()), Ok(vec![hit("Creep", 600)])).await;
        assert_eq!(missing, Err("No results found".to_owned()));
        let (failed, _) = found(Err("rusty".into()), Err("yt-dlp is down".into())).await;
        assert_eq!(failed, Err("yt-dlp is down".to_owned()));
    }

    #[tokio::test]
    async fn typed_words_get_youtubes_first_playable_hit() {
        let mut unplayable = hit("a playlist", 0);
        unplayable.source_url = None;
        let hits = vec![unplayable, hit("Creep (Live)", 900), hit("Creep", 238)];
        let found =
            words::<Error, _, _>("creep live", Ok(hits), || async { Err("not asked".into()) })
                .await
                .unwrap();
        assert_eq!(found.metadata.title.as_deref(), Some("Creep (Live)"));
        assert_eq!(found.how, how(MatchVia::Rusty, MatchGrade::Words));

        let found = words("creep", Err("down"), || async { Ok(vec![hit("Creep", 1)]) })
            .await
            .unwrap();
        assert_eq!(found.how, how(MatchVia::Ytdlp, MatchGrade::Words));
        assert!(words("creep", Err("down"), || async { Ok(Vec::new()) })
            .await
            .is_err());
    }

    /// Only a match has a score: a guess was never recognised.
    #[test]
    fn a_match_records_its_score() {
        let run = |rusty: Answer| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let (_, c) = capture(|| rt.block_on(found(rusty, Ok(Vec::new()))));
            c.histogram(names::MATCH_SCORE, &[("via", "rusty")])
        };
        let scores = run(Ok(vec![hit("Creep", 238)]));
        assert_eq!(scores.len(), 1);
        assert!(scores[0] > 0.9, "{scores:?}");
        assert!(run(Ok(vec![hit("Kriechen", 238)])).is_empty());
    }
}
