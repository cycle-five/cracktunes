//! Saved playlists. Every list is reached through its owner's id. Writes for
//! one owner take turns on the user row, so two commands at once cannot both
//! make a list.
use super::User;
use crate::http_utils;
use crack_common::{errors::CrackedError, messages::PLAYLIST_BAD_NAME, CrackedResult};
use crack_types::{ytdl_for_url, Hint, QueryType};
use songbird::input::AuxMetadata;
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, Transaction};
use std::{collections::HashSet, time::Duration};
use url::Url;

const NAME_MAX_CHARS: usize = 100;
const SPOTIFY_TRACK: &str = "https://open.spotify.com/track/";
/// Hosts of uploaded files, whose links expire.
const EXPIRING_HOSTS: [&str; 2] = ["cdn.discordapp.com", "media.discordapp.net"];

/// PlaylistTrack db structure.
#[derive(Debug, Default)]
pub struct PlaylistTrack {
    pub id: i64,
    pub playlist_id: i32,
    pub metadata_id: i32,
    pub guild_id: Option<i64>,
    pub channel_id: Option<i64>,
}

/// A name for a new list: trimmed, one line, 1 to 100 characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListName(String);

impl ListName {
    pub fn parse(raw: &str) -> CrackedResult<Self> {
        let line = raw
            .split(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if (1..=NAME_MAX_CHARS).contains(&line.chars().count()) {
            Ok(Self(line))
        } else {
            Err(CrackedError::Other(PLAYLIST_BAD_NAME))
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Who is saving, and where they were.
#[derive(Debug, Clone)]
pub struct Saver {
    pub user: i64,
    pub username: String,
    pub guild: i64,
    pub channel: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub name: String,
    pub songs: i64,
}

/// One song of a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSong {
    link: Option<String>,
    title: Option<String>,
    track: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    cover: Option<String>,
    duration: Option<Duration>,
}

impl SavedSong {
    #[must_use]
    pub fn from_hint(song: &Hint) -> Self {
        let meta = song.metadata();
        Self {
            link: song
                .spotify_id
                .as_ref()
                .map(|id| format!("{SPOTIFY_TRACK}{id}")),
            title: meta.title,
            track: meta.track,
            artist: meta.artist,
            album: meta.album,
            cover: meta.thumbnail,
            duration: meta.duration,
        }
    }

    /// `None`: it has no link that lasts.
    #[must_use]
    pub fn from_playing(meta: &AuxMetadata) -> Option<Self> {
        let link = meta.source_url.as_deref()?;
        let url = Url::parse(link).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_some_and(|h| EXPIRING_HOSTS.contains(&h))
        {
            return None;
        }
        Some(Self {
            link: Some(link.to_owned()),
            title: meta.title.clone(),
            track: meta.track.clone(),
            artist: meta.artist.clone(),
            album: meta.album.clone(),
            cover: meta.thumbnail.clone(),
            duration: meta.duration,
        })
    }

    /// A link with a title is queued as it is, with nothing to look up.
    /// `None`: the row holds neither a link nor a title.
    #[must_use]
    pub fn query(&self) -> Option<QueryType> {
        let link = present(&self.link);
        let spotify_id = link
            .and_then(|l| l.strip_prefix(SPOTIFY_TRACK))
            .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()));
        match (link, spotify_id) {
            (Some(link), None) => Some(self.link_query(link)),
            _ => self.hint(spotify_id).map(QueryType::Song),
        }
    }

    #[must_use]
    pub fn metadata(&self) -> AuxMetadata {
        AuxMetadata {
            source_url: self.link.clone(),
            title: self.title.clone(),
            track: self.track.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            thumbnail: self.cover.clone(),
            duration: self.duration,
            ..AuxMetadata::default()
        }
    }

    fn link_query(&self, link: &str) -> QueryType {
        let source = present(&self.title)
            .and_then(|_| ytdl_for_url(http_utils::get_client_old().clone(), link).ok());
        match source {
            Some(ytdl) => QueryType::NewYoutubeDl((ytdl, self.metadata())),
            None => QueryType::VideoLink(link.to_owned()),
        }
    }

    fn hint(&self, spotify_id: Option<&str>) -> Option<Hint> {
        let title = present(&self.track).or_else(|| present(&self.title))?;
        Some(Hint {
            title: title.to_owned(),
            artists: self.artists(),
            album: self.album.clone(),
            duration: self.duration,
            cover: self.cover.clone(),
            spotify_id: spotify_id.map(str::to_owned),
        })
    }

    /// The main artist first. It is read off the `Artist - Track` title, as an
    /// artist's own name may hold a comma. The others stay one entry.
    fn artists(&self) -> Vec<String> {
        let Some(all) = present(&self.artist) else {
            return Vec::new();
        };
        let split = present(&self.track).and_then(|track| {
            let main = self.title.as_deref()?.strip_suffix(track)?;
            let main = main.strip_suffix(" - ")?;
            let rest = all.strip_prefix(main)?;
            if rest.is_empty() {
                Some(vec![main.to_owned()])
            } else {
                let others = rest.strip_prefix(", ")?;
                Some(vec![main.to_owned(), others.to_owned()])
            }
        });
        split.unwrap_or_else(|| vec![all.to_owned()])
    }
}

fn present(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

/// What an `add` did. `created`: the list is new.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Added {
    pub created: bool,
    pub added: usize,
    pub already: usize,
}

impl Playlist {
    /// Makes an empty list. `None`: the name is taken.
    pub async fn create(
        pool: &PgPool,
        by: &Saver,
        name: &ListName,
    ) -> CrackedResult<Option<Playlist>> {
        let mut tx = lock_saver(pool, by).await?;
        if find_in(&mut *tx, by.user, name.as_str()).await?.is_some() {
            return Ok(None);
        }
        let list = insert_list(&mut tx, by.user, name).await?;
        tx.commit().await?;
        Ok(Some(list))
    }

    /// Adds the songs the list does not have yet, in order, making the list if
    /// needed. Repeats within `songs` are kept. When nothing is added, nothing
    /// is written: an empty `songs` makes no list, so do not pass one.
    pub async fn add(
        pool: &PgPool,
        by: &Saver,
        name: &ListName,
        songs: &[SavedSong],
    ) -> CrackedResult<(Playlist, Added)> {
        let mut tx = lock_saver(pool, by).await?;
        let (list, created) = match find_in(&mut *tx, by.user, name.as_str()).await? {
            Some(list) => (list, false),
            None => (insert_list(&mut tx, by.user, name).await?, true),
        };
        let held = sqlx::query!(
            "SELECT m.source_url, m.title, m.artist
             FROM playlist_track pt
             JOIN metadata m ON m.id = pt.metadata_id
             WHERE pt.playlist_id = $1",
            list.id
        )
        .fetch_all(&mut *tx)
        .await?;
        let held: HashSet<_> = held
            .iter()
            .map(|row| identity(&row.source_url, &row.title, &row.artist))
            .collect();
        let new: Vec<&SavedSong> = songs
            .iter()
            .filter(|song| !held.contains(&identity(&song.link, &song.title, &song.artist)))
            .collect();
        let added = Added {
            created,
            added: new.len(),
            already: songs.len() - new.len(),
        };
        if new.is_empty() {
            return Ok((list, added));
        }
        for song in new {
            insert_song(&mut tx, by, list.id, song).await?;
        }
        tx.commit().await?;
        Ok((list, added))
    }

    pub async fn find(pool: &PgPool, user: i64, name: &str) -> CrackedResult<Option<Playlist>> {
        find_in(pool, user, name).await
    }

    pub async fn summaries(pool: &PgPool, user: i64) -> CrackedResult<Vec<PlaylistSummary>> {
        let lists = sqlx::query_as!(
            PlaylistSummary,
            r#"SELECT p.name, COUNT(pt.id) AS "songs!" FROM playlist p
             LEFT JOIN playlist_track pt ON pt.playlist_id = p.id
             WHERE p.user_id = $1
             GROUP BY p.id
             ORDER BY lower(p.name), p.id"#,
            user
        )
        .fetch_all(pool)
        .await?;
        Ok(lists)
    }

    pub async fn songs(
        pool: &PgPool,
        user: i64,
        name: &str,
    ) -> CrackedResult<Option<(Playlist, Vec<SavedSong>)>> {
        let Some(list) = find_in(pool, user, name).await? else {
            return Ok(None);
        };
        let songs = rows_in(pool, list.id)
            .await?
            .into_iter()
            .map(|(_, song)| song)
            .collect();
        Ok(Some((list, songs)))
    }

    /// Takes `song` out of the list if it is still the one at `at` (0 is the
    /// first). `false`: the list changed, and nothing was removed.
    pub async fn remove(
        pool: &PgPool,
        user: i64,
        name: &str,
        at: usize,
        song: &SavedSong,
    ) -> CrackedResult<bool> {
        let mut tx = pool.begin().await?;
        if !lock_user(&mut tx, user).await? {
            return Ok(false);
        }
        let Some(list) = find_in(&mut *tx, user, name).await? else {
            return Ok(false);
        };
        let rows = rows_in(&mut *tx, list.id).await?;
        let Some((row, _)) = rows.get(at).filter(|(_, held)| held == song) else {
            return Ok(false);
        };
        sqlx::query!("DELETE FROM playlist_track WHERE id = $1", *row)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The deleted list, or `None` if there was none by that name.
    pub async fn delete(pool: &PgPool, user: i64, name: &str) -> CrackedResult<Option<Playlist>> {
        let mut tx = pool.begin().await?;
        // No user row, no lists.
        if !lock_user(&mut tx, user).await? {
            return Ok(None);
        }
        let Some(list) = find_in(&mut *tx, user, name).await? else {
            return Ok(None);
        };
        sqlx::query!(
            "DELETE FROM shared_playlist WHERE playlist_id = $1",
            i64::from(list.id)
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!("DELETE FROM playlist_track WHERE playlist_id = $1", list.id)
            .execute(&mut *tx)
            .await?;
        sqlx::query!("DELETE FROM playlist WHERE id = $1", list.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(list))
    }
}

/// A list's songs in its order, each with its `playlist_track` id.
async fn rows_in(db: impl PgExecutor<'_>, list: i32) -> CrackedResult<Vec<(i32, SavedSong)>> {
    let rows = sqlx::query!(
        "SELECT pt.id, m.source_url, m.title, m.track, m.artist, m.album, m.thumbnail, m.duration
         FROM playlist_track pt
         JOIN metadata m ON m.id = pt.metadata_id
         WHERE pt.playlist_id = $1
         ORDER BY pt.id",
        list
    )
    .fetch_all(db)
    .await?;
    let songs = rows
        .into_iter()
        .map(|row| {
            let song = SavedSong {
                link: row.source_url,
                title: row.title,
                track: row.track,
                artist: row.artist,
                album: row.album,
                cover: row.thumbnail,
                duration: u64::try_from(row.duration)
                    .ok()
                    .filter(|secs| *secs > 0)
                    .map(Duration::from_secs),
            };
            (row.id, song)
        })
        .collect();
    Ok(songs)
}

/// What makes two songs the same: the link, or without one the title and
/// artist.
#[derive(Debug, PartialEq, Eq, Hash)]
enum Identity<'a> {
    Link(&'a str),
    Named(Option<&'a str>, Option<&'a str>),
}

fn identity<'a>(
    link: &'a Option<String>,
    title: &'a Option<String>,
    artist: &'a Option<String>,
) -> Identity<'a> {
    match present(link) {
        Some(link) => Identity::Link(link),
        None => Identity::Named(present(title), present(artist)),
    }
}

/// Holds other writes by this owner until the transaction ends.
/// `false`: there is no such user.
async fn lock_user(conn: &mut PgConnection, user: i64) -> CrackedResult<bool> {
    let row = sqlx::query!("SELECT id FROM public.user WHERE id = $1 FOR UPDATE", user)
        .fetch_optional(conn)
        .await?;
    Ok(row.is_some())
}

async fn lock_saver<'a>(pool: &PgPool, by: &Saver) -> CrackedResult<Transaction<'a, Postgres>> {
    User::insert_or_update_user(pool, by.user, by.username.clone()).await?;
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, by.user).await?;
    Ok(tx)
}

/// The exact spelling wins, then the oldest list.
async fn find_in(
    db: impl PgExecutor<'_>,
    user: i64,
    name: &str,
) -> CrackedResult<Option<Playlist>> {
    let list = sqlx::query_as!(
        Playlist,
        "SELECT id, name FROM playlist
         WHERE user_id = $1 AND lower(btrim(name)) = lower($2)
         ORDER BY name = $2 DESC, id
         LIMIT 1",
        user,
        name.trim()
    )
    .fetch_optional(db)
    .await?;
    Ok(list)
}

async fn insert_list(
    conn: &mut PgConnection,
    user: i64,
    name: &ListName,
) -> CrackedResult<Playlist> {
    let list = sqlx::query_as!(
        Playlist,
        "INSERT INTO playlist (name, user_id) VALUES ($1, $2) RETURNING id, name",
        name.as_str(),
        user
    )
    .fetch_one(conn)
    .await?;
    Ok(list)
}

/// A song has its own `metadata` row: a shared one may hold a clip's offset.
async fn insert_song(
    conn: &mut PgConnection,
    by: &Saver,
    list: i32,
    song: &SavedSong,
) -> CrackedResult<()> {
    let seconds = song
        .duration
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0);
    let id = sqlx::query_scalar!(
        "INSERT INTO metadata
         (source_url, title, track, artist, album, thumbnail, start_time, duration)
         VALUES ($1, $2, $3, $4, $5, $6, 0, $7)
         RETURNING id",
        song.link.as_deref(),
        song.title.as_deref(),
        song.track.as_deref(),
        song.artist.as_deref(),
        song.album.as_deref(),
        song.cover.as_deref(),
        seconds
    )
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query!(
        "INSERT INTO playlist_track (playlist_id, metadata_id, guild_id, channel_id)
         VALUES ($1, $2, $3, $4)",
        list,
        id,
        by.guild,
        by.channel
    )
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Added, ListName, Playlist, PlaylistSummary, SavedSong, Saver};
    use crate::db::{gp_saved, User};
    use crack_types::{Hint, QueryType};
    use songbird::input::AuxMetadata;
    use sqlx::PgPool;
    use std::time::Duration;

    static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../crack-core/test_migrations");

    fn saver(user: i64) -> Saver {
        Saver {
            user,
            username: format!("listener{user}"),
            guild: 1,
            channel: 2,
        }
    }

    fn name(raw: &str) -> ListName {
        ListName::parse(raw).unwrap()
    }

    fn video(title: &str) -> SavedSong {
        SavedSong::from_playing(&AuxMetadata {
            title: Some(title.into()),
            source_url: Some(format!("https://youtu.be/{title}")),
            ..Default::default()
        })
        .unwrap()
    }

    /// A new list holding `songs`.
    async fn made(pool: &PgPool, user: i64, raw: &str, songs: &[SavedSong]) -> Playlist {
        let (list, added) = Playlist::add(pool, &saver(user), &name(raw), songs)
            .await
            .unwrap();
        assert!(added.created);
        list
    }

    async fn add(pool: &PgPool, user: i64, raw: &str, songs: &[SavedSong]) -> Added {
        Playlist::add(pool, &saver(user), &name(raw), songs)
            .await
            .unwrap()
            .1
    }

    fn outcome(created: bool, added: usize, already: usize) -> Added {
        Added {
            created,
            added,
            already,
        }
    }

    /// A song from a listing that gave no Spotify id: it has no link.
    fn linkless(title: &str, artist: &str) -> SavedSong {
        SavedSong::from_hint(&Hint {
            title: title.into(),
            artists: vec![artist.into()],
            ..Hint::default()
        })
    }

    fn link_of(song: &SavedSong) -> String {
        match song.query() {
            Some(QueryType::VideoLink(link)) => link,
            Some(QueryType::NewYoutubeDl((_, meta))) => meta.source_url.unwrap(),
            other => panic!("not a link: {other:?}"),
        }
    }

    fn titles(songs: &[SavedSong]) -> Vec<String> {
        songs.iter().map(|s| s.metadata().title.unwrap()).collect()
    }

    fn hint() -> Hint {
        Hint {
            title: "See You Again".into(),
            artists: vec!["Tyler, The Creator".into(), "Kali Uchis".into()],
            album: Some("Flower Boy".into()),
            duration: Some(Duration::from_secs(180)),
            cover: Some("https://i.example/cover.jpg".into()),
            spotify_id: Some("7KA4W4McWYRpgf0fWsJZWB".into()),
        }
    }

    fn song_of(song: &SavedSong) -> Hint {
        match song.query() {
            Some(QueryType::Song(hint)) => hint,
            other => panic!("not a song: {other:?}"),
        }
    }

    #[test]
    fn a_name_is_trimmed_and_bounded() {
        assert_eq!(name(" Gym ").as_str(), "Gym");
        assert!(ListName::parse("").is_err());
        assert!(ListName::parse("   ").is_err());
        assert!(ListName::parse(&"é".repeat(101)).is_err());
        assert!(ListName::parse(&"é".repeat(100)).is_ok());
        assert_eq!(name("a\nb").as_str(), "a b");
    }

    #[test]
    fn a_spotify_song_comes_back_as_it_was() {
        let h = hint();
        let back = song_of(&SavedSong::from_hint(&h));
        assert_eq!(back.match_keys(), h.match_keys());
        assert_eq!(back.search_text(), "See You Again Tyler, The Creator");
        assert_eq!(back.metadata(), h.metadata());
    }

    #[test]
    fn a_song_with_no_spotify_id_is_still_searched_for() {
        let h = Hint {
            spotify_id: None,
            ..hint()
        };
        let saved = SavedSong::from_hint(&h);
        assert_eq!(saved.metadata().source_url, None);
        assert_eq!(song_of(&saved), h);
        let bare = Hint {
            title: "Untitled".into(),
            ..Hint::default()
        };
        assert_eq!(song_of(&SavedSong::from_hint(&bare)), bare);
    }

    #[test]
    fn a_saved_link_is_queued_with_its_title() {
        let song = video("abc");
        match song.query() {
            Some(QueryType::NewYoutubeDl((_, meta))) => {
                assert_eq!(meta, song.metadata());
                assert_eq!(meta.title.as_deref(), Some("abc"));
                assert_eq!(meta.source_url.as_deref(), Some("https://youtu.be/abc"));
            },
            other => panic!("not a read link: {other:?}"),
        }
    }

    #[test]
    fn a_link_without_a_title_is_looked_up() {
        for title in [None, Some(String::new())] {
            let song = SavedSong {
                title,
                ..video("abc")
            };
            match song.query() {
                Some(QueryType::VideoLink(link)) => assert_eq!(link, "https://youtu.be/abc"),
                other => panic!("not a link: {other:?}"),
            }
        }
    }

    #[test]
    fn a_row_with_nothing_is_skipped() {
        let nothing = SavedSong {
            link: None,
            title: None,
            track: None,
            artist: Some("Somebody".into()),
            album: None,
            cover: None,
            duration: None,
        };
        assert!(nothing.query().is_none());
    }

    #[test]
    fn only_a_bare_spotify_track_link_is_searched_for() {
        for link in [
            "https://open.spotify.com/track/7KA4W4McWYRpgf0fWsJZWB?si=x",
            "https://open.spotify.com/track/",
        ] {
            let song = SavedSong {
                link: Some(link.to_owned()),
                ..SavedSong::from_hint(&hint())
            };
            assert_eq!(link_of(&song), link);
        }
    }

    #[test]
    fn an_uploaded_file_is_not_saved() {
        for link in [
            Some("https://cdn.discordapp.com/attachments/1/2/a.mp3"),
            Some("https://media.discordapp.net/attachments/1/2/a.mp3"),
            Some("/tmp/a.mp3"),
            Some("file:///tmp/a.mp3"),
            Some(""),
            None,
        ] {
            let meta = AuxMetadata {
                title: Some("Upload".into()),
                source_url: link.map(str::to_owned),
                ..Default::default()
            };
            assert_eq!(SavedSong::from_playing(&meta), None, "{link:?}");
        }
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn someone_new_can_make_a_list(pool: PgPool) {
        assert!(User::get_user(&pool, 100).await.is_none());
        let made = Playlist::create(&pool, &saver(100), &name("Gym"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(made.name, "Gym");
        assert_eq!(
            Playlist::find(&pool, 100, " gym ").await.unwrap(),
            Some(made)
        );
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_name_is_taken_whatever_its_case(pool: PgPool) {
        let make = |user, raw: &'static str| {
            let pool = pool.clone();
            async move {
                Playlist::create(&pool, &saver(user), &name(raw))
                    .await
                    .unwrap()
            }
        };
        assert!(make(100, "Gym").await.is_some());
        assert!(make(100, "gym").await.is_none());
        assert!(make(200, "gym").await.is_some());
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn nobody_reaches_another_persons_list(pool: PgPool) {
        let made = made(&pool, 1, "Gym", &[video("a")]).await;
        User::insert_or_update_user(&pool, 2, "listener2".into())
            .await
            .unwrap();
        for wanted in ["Gym".to_owned(), made.id.to_string()] {
            assert_eq!(Playlist::find(&pool, 2, &wanted).await.unwrap(), None);
            assert_eq!(Playlist::songs(&pool, 2, &wanted).await.unwrap(), None);
            assert_eq!(Playlist::delete(&pool, 2, &wanted).await.unwrap(), None);
        }
        assert_eq!(Playlist::summaries(&pool, 2).await.unwrap(), vec![]);
        let (kept, songs) = Playlist::songs(&pool, 1, "Gym").await.unwrap().unwrap();
        assert_eq!(kept, made);
        assert_eq!(titles(&songs), ["a"]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn songs_come_back_in_the_order_they_went_in(pool: PgPool) {
        let five = ["a", "b", "c", "d", "e"].map(video);
        made(&pool, 1, "Gym", &five).await;
        add(&pool, 1, "Gym", &[video("f")]).await;
        // Move the first song's rows to the end of their tables.
        for sql in [
            "UPDATE metadata SET title = title WHERE title = 'a'",
            "UPDATE playlist_track SET guild_id = guild_id
             WHERE metadata_id IN (SELECT id FROM metadata WHERE title = 'a')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        let (_, songs) = Playlist::songs(&pool, 1, "Gym").await.unwrap().unwrap();
        assert_eq!(titles(&songs), ["a", "b", "c", "d", "e", "f"]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn adding_twice_keeps_one(pool: PgPool) {
        let one = |title| add(&pool, 1, "Gym", std::slice::from_ref(title));
        let (a, b) = (video("a"), video("b"));
        assert_eq!(one(&a).await, outcome(true, 1, 0));
        assert_eq!(one(&a).await, outcome(false, 0, 1));
        assert_eq!(one(&b).await, outcome(false, 1, 0));
        let (_, songs) = Playlist::songs(&pool, 1, "Gym").await.unwrap().unwrap();
        assert_eq!(titles(&songs), ["a", "b"]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn two_adds_at_once_make_one_list(pool: PgPool) {
        let (by, list) = (saver(1), name("Gym"));
        let (first, second) = ([video("a")], [video("b")]);
        let (a, b) = tokio::join!(
            Playlist::add(&pool, &by, &list, &first),
            Playlist::add(&pool, &by, &list, &second)
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(
            Playlist::summaries(&pool, 1).await.unwrap(),
            vec![PlaylistSummary {
                name: "Gym".into(),
                songs: 2
            }]
        );
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn an_offset_is_not_saved(pool: PgPool) {
        sqlx::query(
            "INSERT INTO metadata (source_url, start_time) VALUES ('https://youtu.be/a', 30)",
        )
        .execute(&pool)
        .await
        .unwrap();
        add(&pool, 1, "Gym", &[video("a")]).await;
        let start: i64 = sqlx::query_scalar(
            "SELECT m.start_time FROM metadata m
             JOIN playlist_track pt ON pt.metadata_id = m.id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(start, 0);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn old_rows_still_work(pool: PgPool) {
        User::insert_or_update_user(&pool, 1, "listener1".into())
            .await
            .unwrap();
        let list = || async {
            sqlx::query_scalar::<_, i32>(
                "INSERT INTO playlist (name, user_id) VALUES ('Mix', 1) RETURNING id",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let older = list().await;
        list().await;
        sqlx::query(
            "WITH m AS (INSERT INTO metadata (track, artist, duration)
                        VALUES ('Song', 'Somebody', 0) RETURNING id)
             INSERT INTO playlist_track (playlist_id, metadata_id) SELECT $1, id FROM m",
        )
        .bind(older)
        .execute(&pool)
        .await
        .unwrap();

        let (found, songs) = Playlist::songs(&pool, 1, "Mix").await.unwrap().unwrap();
        assert_eq!(found.id, older);
        let song = song_of(&songs[0]);
        assert_eq!(song.title, "Song");
        assert_eq!(song.artists, ["Somebody"]);
        assert_eq!(song.duration, None);

        assert!(Playlist::delete(&pool, 1, "Mix").await.unwrap().is_some());
        assert!(Playlist::delete(&pool, 1, "Mix").await.unwrap().is_some());
        assert_eq!(Playlist::delete(&pool, 1, "Mix").await.unwrap(), None);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn deleting_the_aux_anonymous_list_lets_it_be_made_again(pool: PgPool) {
        let aux = AuxMetadata {
            source_url: Some("https://example.com/song".into()),
            ..Default::default()
        };
        let save = || gp_saved::save(&pool, 1, "listener1".into(), 1, 2, &aux);
        assert!(save().await.unwrap());
        assert!(Playlist::delete(&pool, 1, "Aux Anonymous saved")
            .await
            .unwrap()
            .is_some());
        assert!(gp_saved::load(&pool, 1).await.unwrap().is_empty());
        assert!(save().await.unwrap());
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn every_field_comes_back(pool: PgPool) {
        let playing = SavedSong::from_playing(&AuxMetadata {
            source_url: Some("http://example.com/song".into()),
            title: Some("A title".into()),
            track: Some("A track".into()),
            artist: Some("An artist".into()),
            album: Some("An album".into()),
            thumbnail: Some("https://i.example/thumb.jpg".into()),
            duration: Some(Duration::from_secs(200)),
            start_time: Some(Duration::from_secs(30)),
            ..Default::default()
        })
        .unwrap();
        let saved = [SavedSong::from_hint(&hint()), playing];
        made(&pool, 1, "Gym", &saved).await;
        let (_, songs) = Playlist::songs(&pool, 1, "Gym").await.unwrap().unwrap();
        assert_eq!(songs, saved);
        let meta = songs[1].metadata();
        assert_eq!(meta.source_url.as_deref(), Some("http://example.com/song"));
        assert_eq!(meta.title.as_deref(), Some("A title"));
        assert_eq!(meta.track.as_deref(), Some("A track"));
        assert_eq!(meta.artist.as_deref(), Some("An artist"));
        assert_eq!(meta.album.as_deref(), Some("An album"));
        assert_eq!(
            meta.thumbnail.as_deref(),
            Some("https://i.example/thumb.jpg")
        );
        assert_eq!(meta.duration, Some(Duration::from_secs(200)));
        assert_eq!(meta.start_time, None);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn the_exact_spelling_wins_then_the_oldest(pool: PgPool) {
        // The newer row goes in first, so a scan meets it first and only the
        // ordering can put the older one ahead.
        let (older, newer) = (1000, 1001);
        for (id, raw) in [(newer, "mix"), (older, "Mix")] {
            sqlx::query("INSERT INTO playlist (id, name, user_id) VALUES ($1, $2, 1)")
                .bind(id)
                .bind(raw)
                .execute(&pool)
                .await
                .unwrap();
        }
        for (wanted, id) in [("Mix", older), ("mix", newer), ("MIX", older)] {
            let found = Playlist::find(&pool, 1, wanted).await.unwrap().unwrap();
            assert_eq!(found.id, id, "{wanted}");
        }
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn an_old_name_with_spaces_is_still_reached(pool: PgPool) {
        let id = sqlx::query_scalar::<_, i32>(
            "INSERT INTO playlist (name, user_id) VALUES ('Gym ', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let old = Playlist {
            id,
            name: "Gym ".into(),
        };
        assert_eq!(
            Playlist::find(&pool, 1, "gym").await.unwrap(),
            Some(old.clone())
        );
        let (found, _) = Playlist::songs(&pool, 1, "gym").await.unwrap().unwrap();
        assert_eq!(found, old);
        assert_eq!(Playlist::delete(&pool, 1, "gym").await.unwrap(), Some(old));
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_shared_list_can_be_deleted(pool: PgPool) {
        let made = made(&pool, 1, "Gym", &[video("a")]).await;
        sqlx::query(
            "INSERT INTO shared_playlist (playlist_id, shared_with_user_id) VALUES ($1, 2)",
        )
        .bind(i64::from(made.id))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(Playlist::delete(&pool, 1, "Gym").await.unwrap(), Some(made));
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_song_can_be_in_two_lists(pool: PgPool) {
        let one = |list, title| {
            let pool = pool.clone();
            async move { add(&pool, 1, list, &[video(title)]).await }
        };
        assert!(one("A", "a").await.created);
        assert!(one("B", "b").await.created);
        assert_eq!(one("B", "a").await, outcome(false, 1, 0));
        assert_eq!(one("C", "a").await, outcome(true, 1, 0));
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn lists_are_counted_and_ordered_by_name(pool: PgPool) {
        made(&pool, 1, "Zed", &[video("a"), video("b")]).await;
        Playlist::create(&pool, &saver(1), &name("apple"))
            .await
            .unwrap()
            .unwrap();
        let summary = |name: &str, songs| PlaylistSummary {
            name: name.into(),
            songs,
        };
        assert_eq!(
            Playlist::summaries(&pool, 1).await.unwrap(),
            vec![summary("apple", 0), summary("Zed", 2)]
        );
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn adding_to_a_list_skips_what_it_has(pool: PgPool) {
        made(&pool, 1, "Gym", &[video("a"), video("b")]).await;
        let added = add(&pool, 1, "gym", &[video("b"), video("c"), video("c")]).await;
        assert_eq!(added, outcome(false, 2, 1));
        let (_, songs) = Playlist::songs(&pool, 1, "Gym").await.unwrap().unwrap();
        assert_eq!(titles(&songs), ["a", "b", "c", "c"]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_linkless_song_is_known_by_title_and_artist(pool: PgPool) {
        made(&pool, 1, "Gym", &[linkless("Song", "One")]).await;
        let again = add(&pool, 1, "Gym", &[linkless("Song", "One")]).await;
        assert_eq!(again, outcome(false, 0, 1));
        let other = add(&pool, 1, "Gym", &[linkless("Song", "Two")]).await;
        assert_eq!(other, outcome(false, 1, 0));
        // The same title and artist with a link is another song.
        let linked = SavedSong {
            link: Some("https://youtu.be/x".into()),
            ..linkless("Song", "One")
        };
        assert_eq!(add(&pool, 1, "Gym", &[linked]).await, outcome(false, 1, 0));
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn adding_to_another_persons_list_makes_your_own(pool: PgPool) {
        let theirs = made(&pool, 1, "Gym", &[video("a")]).await;
        let mine = made(&pool, 2, "Gym", &[video("a")]).await;
        assert_ne!(mine.id, theirs.id);
        add(&pool, 2, "Gym", &[video("b")]).await;
        let (_, songs) = Playlist::songs(&pool, 1, "Gym").await.unwrap().unwrap();
        assert_eq!(titles(&songs), ["a"]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn adding_nothing_makes_no_list(pool: PgPool) {
        assert_eq!(add(&pool, 1, "Gym", &[]).await, outcome(true, 0, 0));
        assert_eq!(Playlist::find(&pool, 1, "Gym").await.unwrap(), None);
    }

    /// The row ids of a list, in its order.
    async fn row_ids(pool: &PgPool, list: i32) -> Vec<i32> {
        sqlx::query_scalar("SELECT id FROM playlist_track WHERE playlist_id = $1 ORDER BY id")
            .bind(list)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn held(pool: &PgPool, user: i64, raw: &str) -> Vec<String> {
        let (_, songs) = Playlist::songs(pool, user, raw).await.unwrap().unwrap();
        titles(&songs)
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn removing_takes_out_that_one(pool: PgPool) {
        // Repeats within one add are kept.
        let songs = [video("a"), video("b"), video("a"), video("c")];
        let list = made(&pool, 1, "Gym", &songs).await;
        let before = row_ids(&pool, list.id).await;
        assert!(Playlist::remove(&pool, 1, " gym ", 2, &video("a"))
            .await
            .unwrap());
        assert_eq!(held(&pool, 1, "Gym").await, ["a", "b", "c"]);
        assert_eq!(
            row_ids(&pool, list.id).await,
            [before[0], before[1], before[3]]
        );
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_song_that_moved_is_not_removed(pool: PgPool) {
        made(&pool, 1, "Gym", &[video("a"), video("b")]).await;
        for at in [0, 2] {
            assert!(!Playlist::remove(&pool, 1, "Gym", at, &video("b"))
                .await
                .unwrap());
        }
        assert_eq!(held(&pool, 1, "Gym").await, ["a", "b"]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn nobody_removes_from_another_persons_list(pool: PgPool) {
        made(&pool, 1, "Gym", &[video("a")]).await;
        // No user row, then a user with no such list.
        assert!(!Playlist::remove(&pool, 2, "Gym", 0, &video("a"))
            .await
            .unwrap());
        User::insert_or_update_user(&pool, 2, "listener2".into())
            .await
            .unwrap();
        assert!(!Playlist::remove(&pool, 2, "Gym", 0, &video("a"))
            .await
            .unwrap());
        assert_eq!(held(&pool, 1, "Gym").await, ["a"]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn two_removes_at_once_take_out_one_song(pool: PgPool) {
        // Each would hold the song at place 0 again, were it removed twice.
        let songs = [video("a"), video("b"), video("c")];
        for round in 0..20 {
            let list = format!("list {round}");
            made(&pool, 1, &list, &songs).await;
            let remove = || Playlist::remove(&pool, 1, &list, 0, &songs[0]);
            let (first, second) = tokio::join!(remove(), remove());
            assert_ne!(first.unwrap(), second.unwrap(), "{list}");
            assert_eq!(held(&pool, 1, &list).await, ["b", "c"], "{list}");
        }
    }
}
