//! What is known about a song before it is found on YouTube.
use songbird::input::AuxMetadata;
use std::time::Duration;

/// A song as its source describes it: Spotify, Lyra or Deezer name songs, but
/// give nothing playable. It is searched for by [`Hint::search_text`], and its
/// place in the queue shows [`Hint::metadata`] until the search lands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hint {
    pub title: String,
    /// In the source's order, the main artist first. Empty when unknown.
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub duration: Option<Duration>,
    /// The cover art's URL.
    pub cover: Option<String>,
}

impl Hint {
    /// The text the song is searched for by: the title, then the main artist.
    /// The others are left out: a long credit crowds the title out, and few
    /// uploads name them all.
    #[must_use]
    pub fn search_text(&self) -> String {
        match self.artists.first() {
            Some(artist) => format!("{} {artist}", self.title),
            None => self.title.clone(),
        }
    }

    /// The song's name for people: `Artist - Title`, as most YouTube titles
    /// read, so a row changes little when the search lands. The main artist
    /// only: a long credit would push the title out of a cut line.
    #[must_use]
    pub fn name(&self) -> String {
        match self.artists.first() {
            Some(artist) => format!("{artist} - {}", self.title),
            None => self.title.clone(),
        }
    }

    /// What a queue row shows while the song is looked up. No `source_url`:
    /// there is nothing to play yet.
    #[must_use]
    pub fn metadata(&self) -> AuxMetadata {
        AuxMetadata {
            title: Some(self.name()),
            track: Some(self.title.clone()),
            artist: (!self.artists.is_empty()).then(|| self.artists.join(", ")),
            album: self.album.clone(),
            duration: self.duration,
            thumbnail: self.cover.clone(),
            ..AuxMetadata::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Hint;
    use std::time::Duration;

    fn hint(artists: &[&str]) -> Hint {
        Hint {
            title: "Under Pressure".into(),
            artists: artists.iter().map(|a| (*a).to_owned()).collect(),
            album: Some("Hot Space".into()),
            duration: Some(Duration::from_secs(248)),
            cover: Some("https://i.example/cover.jpg".into()),
        }
    }

    #[test]
    fn it_is_searched_by_title_then_main_artist() {
        assert_eq!(
            hint(&["Queen", "David Bowie"]).search_text(),
            "Under Pressure Queen"
        );
        assert_eq!(hint(&[]).search_text(), "Under Pressure");
    }

    #[test]
    fn it_is_named_by_its_main_artist_and_title() {
        assert_eq!(
            hint(&["Queen", "David Bowie"]).name(),
            "Queen - Under Pressure"
        );
        assert_eq!(hint(&[]).name(), "Under Pressure");
    }

    #[test]
    fn its_metadata_has_everything_but_a_link() {
        let meta = hint(&["Queen", "David Bowie"]).metadata();
        assert_eq!(meta.title.as_deref(), Some("Queen - Under Pressure"));
        assert_eq!(meta.artist.as_deref(), Some("Queen, David Bowie"));
        assert_eq!(meta.album.as_deref(), Some("Hot Space"));
        assert_eq!(meta.duration, Some(Duration::from_secs(248)));
        assert_eq!(
            meta.thumbnail.as_deref(),
            Some("https://i.example/cover.jpg")
        );
        assert_eq!(meta.source_url, None);
        assert_eq!(hint(&[]).metadata().artist, None);
    }
}
