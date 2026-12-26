//! Private Aux Anonymous bookmarks backed by playlists. All writes for one owner serialize
//! on the user row, including the URL duplicate check and first-list creation.
use super::User;
use crack_common::{errors::CrackedError, CrackedResult};
use songbird::input::AuxMetadata;
use sqlx::PgPool;

/// The name a new saved list takes. It is an ordinary playlist row, so the
/// `/playlist` commands can see it; when the owner already has a playlist by
/// this name, the new list takes the first free "Aux Anonymous saved N" instead.
/// Lists made before the game was renamed keep the name "GP saved": the list is
/// found by id, through `gp_saved_playlist`, so its name does not matter.
const LIST_NAME: &str = "Aux Anonymous saved";

pub async fn save(
    pool: &PgPool,
    owner: i64,
    username: String,
    guild: i64,
    channel: i64,
    aux: &AuxMetadata,
) -> CrackedResult<bool> {
    let url = aux
        .source_url
        .as_deref()
        .filter(|u| !u.is_empty())
        .ok_or(CrackedError::Other("This song has no playable URL."))?;
    User::insert_or_update_user(pool, owner, username).await?;
    let mut tx = pool.begin().await?;
    sqlx::query!("SELECT id FROM public.user WHERE id = $1 FOR UPDATE", owner)
        .fetch_one(&mut *tx)
        .await?;
    let existing = sqlx::query_scalar!(
        "SELECT playlist_id FROM gp_saved_playlist WHERE user_id = $1",
        owner
    )
    .fetch_optional(&mut *tx)
    .await?;
    let playlist = match existing {
        Some(id) => id,
        None => {
            let taken = sqlx::query_scalar!(
                "SELECT name FROM playlist WHERE user_id = $1 AND name LIKE 'Aux Anonymous saved%'",
                owner
            )
            .fetch_all(&mut *tx)
            .await?;
            let name = free_name(&taken);
            let id = sqlx::query_scalar!(
                "INSERT INTO playlist (name, user_id) VALUES ($1, $2) RETURNING id",
                name,
                owner
            )
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query!(
                "INSERT INTO gp_saved_playlist (user_id, playlist_id) VALUES ($1, $2)",
                owner,
                id
            )
            .execute(&mut *tx)
            .await?;
            id
        },
    };
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS(SELECT 1 FROM playlist_track pt
         JOIN metadata m ON m.id = pt.metadata_id
         WHERE pt.playlist_id = $1 AND m.source_url = $2) AS "exists!""#,
        playlist,
        url
    )
    .fetch_one(&mut *tx)
    .await?;
    if exists {
        tx.commit().await?;
        return Ok(false);
    }
    // Store our own full-song metadata: never reuse a row containing a clip offset.
    let super::metadata::MetadataAnd::Track(metadata, _) =
        super::metadata::aux_metadata_to_db_structures(aux, guild, channel)?;
    let id = sqlx::query_scalar!(
        "INSERT INTO metadata
         (source_url, title, track, artist, album, thumbnail, start_time,
          duration, date, channels, channel, sample_rate)
         VALUES ($1, $2, $3, $4, $5, $6, 0, $7, $8, $9, $10, $11)
         RETURNING id",
        url,
        metadata.title,
        metadata.track,
        metadata.artist,
        metadata.album,
        metadata.thumbnail,
        metadata.duration,
        metadata.date,
        metadata.channels,
        metadata.channel,
        metadata.sample_rate
    )
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query!(
        "INSERT INTO playlist_track (playlist_id, metadata_id, guild_id, channel_id)
         VALUES ($1, $2, $3, $4)",
        playlist,
        id,
        guild,
        channel
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// The first of "Aux Anonymous saved", "Aux Anonymous saved 2", "Aux Anonymous saved 3", ... not in `taken`.
fn free_name(taken: &[String]) -> String {
    std::iter::once(LIST_NAME.to_owned())
        .chain((2..).map(|n| format!("{LIST_NAME} {n}")))
        .find(|name| !taken.contains(name))
        .expect("an unbounded sequence has a free name")
}

/// The owner's saved songs' links, in the order they were saved.
pub async fn load(pool: &PgPool, owner: i64) -> CrackedResult<Vec<String>> {
    let urls = sqlx::query_scalar!(
        r#"SELECT m.source_url AS "source_url!" FROM metadata m
         JOIN playlist_track pt ON pt.metadata_id = m.id
         JOIN gp_saved_playlist p ON p.playlist_id = pt.playlist_id
         WHERE p.user_id = $1 AND m.source_url <> '' ORDER BY pt.id"#,
        owner
    )
    .fetch_all(pool)
    .await?;
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::{free_name, load, save};
    use songbird::input::AuxMetadata;
    use sqlx::PgPool;
    static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../crack-core/test_migrations");
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn save_load_private_and_idempotent(pool: PgPool) {
        let aux = AuxMetadata {
            source_url: Some("https://example.com/song".into()),
            title: Some("Song".into()),
            start_time: Some(std::time::Duration::from_secs(30)),
            ..Default::default()
        };
        assert!(save(&pool, 100, "listener".into(), 1, 2, &aux)
            .await
            .unwrap());
        assert!(!save(&pool, 100, "listener".into(), 1, 2, &aux)
            .await
            .unwrap());
        let tracks = load(&pool, 100).await.unwrap();
        assert_eq!(tracks, vec!["https://example.com/song".to_owned()]);
        // The clip offset is not kept: the saved song plays in full.
        let start: Vec<i64> = sqlx::query_scalar("SELECT start_time FROM metadata")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(start.iter().all(|s| *s == 0));
        assert!(load(&pool, 200).await.unwrap().is_empty());
        assert!(save(&pool, 200, "other".into(), 1, 2, &aux).await.unwrap());
        assert_eq!(load(&pool, 100).await.unwrap().len(), 1);
        let next = AuxMetadata {
            source_url: Some("https://example.com/next".into()),
            ..Default::default()
        };
        let (a, b) = tokio::join!(
            save(&pool, 100, "listener".into(), 1, 2, &next),
            save(&pool, 100, "listener".into(), 1, 2, &next)
        );
        assert_ne!(a.unwrap(), b.unwrap());
        assert_eq!(load(&pool, 100).await.unwrap().len(), 2);
    }

    #[test]
    fn free_name_skips_names_the_owner_already_uses() {
        assert_eq!(free_name(&[]), "Aux Anonymous saved");
        assert_eq!(
            free_name(&["Aux Anonymous saved".into()]),
            "Aux Anonymous saved 2"
        );
        assert_eq!(
            free_name(&["Aux Anonymous saved".into(), "Aux Anonymous saved 2".into()]),
            "Aux Anonymous saved 3"
        );
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn save_does_not_take_a_users_own_playlist_name(pool: PgPool) {
        crate::db::User::insert_or_update_user(&pool, 300, "owner".into())
            .await
            .unwrap();
        sqlx::query("INSERT INTO playlist (name, user_id) VALUES ('Aux Anonymous saved', 300)")
            .execute(&pool)
            .await
            .unwrap();
        let aux = AuxMetadata {
            source_url: Some("https://example.com/song".into()),
            ..Default::default()
        };
        assert!(save(&pool, 300, "owner".into(), 1, 2, &aux).await.unwrap());
        let mut names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM playlist WHERE user_id = 300")
                .fetch_all(&pool)
                .await
                .unwrap();
        names.sort();
        assert_eq!(names, ["Aux Anonymous saved", "Aux Anonymous saved 2"]);
    }
}
