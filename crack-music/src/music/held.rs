//! What a place held for a loading track shows, from what was asked for.

use crate::music::guild_queue::Held;
use crack_types::QueryType;

/// The longest label a pending entry shows.
pub const LABEL_MAX: usize = 80;

/// `s` as a label: at most [`LABEL_MAX`] characters, the cut marked with `…`.
#[must_use]
pub fn truncate_label(s: &str) -> String {
    if s.chars().count() <= LABEL_MAX {
        return s.to_owned();
    }
    s.chars()
        .take(LABEL_MAX - 1)
        .chain(std::iter::once('…'))
        .collect()
}

/// What a pending entry is called while its track resolves: the link, the
/// keywords or the file name, cut to [`LABEL_MAX`].
#[must_use]
pub fn label_of(query: &QueryType) -> String {
    let raw = match query {
        QueryType::VideoLink(text) | QueryType::PlaylistLink(text) | QueryType::Keywords(text) => {
            text.clone()
        },
        QueryType::Song(song) => song.name(),
        QueryType::Songs(songs) => format!("{} tracks", songs.len()),
        QueryType::File(file) => file.filename.to_string(),
        QueryType::NewYoutubeDl((_, metadata)) => metadata
            .title
            .clone()
            .or_else(|| metadata.source_url.clone())
            .unwrap_or_else(|| "track".to_owned()),
        QueryType::None => "track".to_owned(),
    };
    truncate_label(&raw)
}

/// The place to hold for `query` while its track resolves: a song shows what
/// its source said of it, anything else only its label.
#[must_use]
pub fn held_of(query: &QueryType) -> Held {
    let mut held = Held::from(label_of(query));
    if let QueryType::Song(song) = query {
        held.meta = song.metadata();
    }
    held.asked = Some(query.clone());
    held
}
