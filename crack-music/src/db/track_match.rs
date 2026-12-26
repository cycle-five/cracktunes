//! Which YouTube video each song was matched to: the match cache.
//!
//! Only songs their source describes are kept (a Spotify, Lyra or Deezer
//! link). Words a person typed are not: they are searched for as they are.

use crack_metrics::{MatchGrade, MatchVia};
use crack_musicreco::video_id_from_url;
use crack_testing::{Matched, SongMatch};
use crack_types::Hint;
use songbird::input::AuxMetadata;
use sqlx::PgPool;
use std::{future::Future, time::Duration};

/// How long a match is trusted. Past it the song is searched for again, and
/// the old match stands in only if that search fails.
const FRESH_DAYS: i32 = 30;
/// A guess is looked at again sooner: a better hit may have turned up.
const GUESS_FRESH_DAYS: i32 = 7;
/// A video that has been gone this many times is forgotten.
const MISSES_TO_DROP: i32 = 2;

/// How long the match cache may take. A search takes about a second, so one
/// that is slower than this is no help.
const CACHE_LIMIT: Duration = Duration::from_secs(1);

/// Run one match cache query within [`CACHE_LIMIT`]; a failure is logged and
/// `None`.
pub async fn promptly<T>(query: impl Future<Output = Result<T, sqlx::Error>>) -> Option<T> {
    match tokio::time::timeout(CACHE_LIMIT, query).await {
        Ok(Ok(answer)) => Some(answer),
        Ok(Err(e)) => {
            tracing::warn!("match cache: {e}");
            None
        },
        Err(_) => {
            tracing::warn!("match cache: no answer within {CACHE_LIMIT:?}");
            None
        },
    }
}

/// A match found in the cache.
#[derive(Debug, Clone)]
pub struct Cached {
    pub found: SongMatch,
    /// Old enough to be searched for again.
    pub stale: bool,
}

pub struct TrackMatch;

impl TrackMatch {
    /// The match for `song`, by the most telling of its keys that has one.
    ///
    /// # Errors
    /// Any sqlx failure.
    pub async fn get(pool: &PgPool, song: &Hint) -> Result<Option<Cached>, sqlx::Error> {
        let keys = song.match_keys();
        let row = sqlx::query!(
            r#"SELECT video_id, title, channel, duration_ms, score,
                      matched_at < now() - make_interval(
                          days => CASE WHEN score IS NULL THEN $3::int4 ELSE $2::int4 END
                      ) AS "stale!"
               FROM track_match
               WHERE key = ANY($1)
               ORDER BY array_position($1, key)
               LIMIT 1"#,
            &keys,
            FRESH_DAYS,
            GUESS_FRESH_DAYS,
        )
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|row| {
            let url = format!("https://www.youtube.com/watch?v={}", row.video_id);
            let metadata = AuxMetadata {
                title: Some(row.title),
                artist: row.channel.clone(),
                channel: row.channel,
                duration: row
                    .duration_ms
                    .and_then(|ms| u64::try_from(ms).ok())
                    .map(Duration::from_millis),
                source_url: Some(url.clone()),
                thumbnail: Some(format!(
                    "https://i.ytimg.com/vi/{}/hqdefault.jpg",
                    row.video_id
                )),
                ..AuxMetadata::default()
            };
            Cached {
                found: SongMatch {
                    url,
                    metadata,
                    how: Matched {
                        via: MatchVia::Cache,
                        grade: MatchGrade::of(row.score),
                    },
                    score: row.score,
                },
                stale: row.stale,
            }
        }))
    }

    /// Keep `found` as the match for `song`, under each of its keys, stamped
    /// now. A hit that is not a YouTube video is not kept.
    ///
    /// # Errors
    /// Any sqlx failure.
    pub async fn put(pool: &PgPool, song: &Hint, found: &SongMatch) -> Result<(), sqlx::Error> {
        let Some(video_id) = video_id_from_url(&found.url) else {
            return Ok(());
        };
        let meta = &found.metadata;
        sqlx::query!(
            "INSERT INTO track_match
                 (key, video_id, title, channel, duration_ms, via, score)
             SELECT key, $2, $3, $4, $5, $6, $7 FROM UNNEST($1::text[]) AS key
             ON CONFLICT (key) DO UPDATE SET
                 video_id = EXCLUDED.video_id,
                 title = EXCLUDED.title,
                 channel = EXCLUDED.channel,
                 duration_ms = EXCLUDED.duration_ms,
                 via = EXCLUDED.via,
                 score = EXCLUDED.score,
                 misses = 0,
                 matched_at = now()",
            &song.match_keys(),
            video_id,
            meta.title.as_deref().unwrap_or(&song.title),
            meta.channel.as_deref().or(meta.artist.as_deref()),
            meta.duration
                .and_then(|d| i64::try_from(d.as_millis()).ok()),
            found.how.via.as_str(),
            found.score,
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// The video at `url` is gone. The second time, every song matched to it
    /// is forgotten and will be searched for again.
    ///
    /// # Errors
    /// Any sqlx failure.
    pub async fn missed(pool: &PgPool, url: &str) -> Result<(), sqlx::Error> {
        let Some(video_id) = video_id_from_url(url) else {
            return Ok(());
        };
        let mut tx = pool.begin().await?;
        sqlx::query!(
            "UPDATE track_match SET misses = misses + 1 WHERE video_id = $1",
            video_id
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "DELETE FROM track_match WHERE video_id = $1 AND misses >= $2",
            video_id,
            MISSES_TO_DROP
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../crack-core/test_migrations");

    /// A database that does not answer costs a moment, not the song.
    #[tokio::test(start_paused = true)]
    async fn a_cache_that_hangs_is_given_up_on() {
        let began = tokio::time::Instant::now();
        let hung = std::future::pending::<Result<(), sqlx::Error>>();
        assert!(promptly(hung).await.is_none());
        assert_eq!(began.elapsed(), CACHE_LIMIT);
        assert!(promptly(async { Err::<(), _>(sqlx::Error::PoolClosed) })
            .await
            .is_none());
    }

    fn creep(spotify_id: Option<&str>) -> Hint {
        Hint {
            title: "Creep".into(),
            artists: vec!["Radiohead".into()],
            duration: Some(Duration::from_secs(238)),
            spotify_id: spotify_id.map(str::to_owned),
            ..Hint::default()
        }
    }

    fn video(id: &str, score: Option<f32>) -> SongMatch {
        let url = format!("https://www.youtube.com/watch?v={id}");
        SongMatch {
            metadata: AuxMetadata {
                title: Some("Radiohead - Creep".into()),
                channel: Some("Radiohead".into()),
                duration: Some(Duration::from_secs(237)),
                source_url: Some(url.clone()),
                ..AuxMetadata::default()
            },
            url,
            how: Matched {
                via: MatchVia::Rusty,
                grade: MatchGrade::of(score),
            },
            score,
        }
    }

    /// Make every row `days` old.
    async fn age(pool: &PgPool, days: i32) {
        sqlx::query("UPDATE track_match SET matched_at = now() - make_interval(days => $1)")
            .bind(days)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn url_of(pool: &PgPool, song: &Hint) -> Option<String> {
        let cached = TrackMatch::get(pool, song).await.unwrap()?;
        Some(cached.found.url)
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_match_comes_back_as_it_was_found(pool: PgPool) {
        let song = creep(Some("70LcF31zb1H0PyJoS1Sx1r"));
        assert!(TrackMatch::get(&pool, &song).await.unwrap().is_none());
        TrackMatch::put(&pool, &song, &video("XFkzRNyygfk", Some(0.99)))
            .await
            .unwrap();
        let Cached { found, stale } = TrackMatch::get(&pool, &song).await.unwrap().unwrap();
        assert!(!stale);
        assert_eq!(found.url, "https://www.youtube.com/watch?v=XFkzRNyygfk");
        assert_eq!(found.how.via, MatchVia::Cache);
        assert_eq!(found.how.grade, MatchGrade::Strong);
        assert_eq!(found.score, Some(0.99));
        let meta = found.metadata;
        assert_eq!(meta.title.as_deref(), Some("Radiohead - Creep"));
        assert_eq!(meta.artist.as_deref(), Some("Radiohead"));
        assert_eq!(meta.duration, Some(Duration::from_secs(237)));
        assert_eq!(meta.source_url, Some(found.url));
        assert!(meta.thumbnail.unwrap().contains("XFkzRNyygfk"));
    }

    /// A Lyra or Deezer link to a song a Spotify link already matched, and the
    /// other way round.
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_song_is_known_by_its_id_and_by_its_name(pool: PgPool) {
        let by_id = creep(Some("70LcF31zb1H0PyJoS1Sx1r"));
        TrackMatch::put(&pool, &by_id, &video("XFkzRNyygfk", Some(0.9)))
            .await
            .unwrap();
        let expected = Some("https://www.youtube.com/watch?v=XFkzRNyygfk".to_owned());
        assert_eq!(url_of(&pool, &creep(None)).await, expected);
        // The same recording under another id, as on a compilation.
        assert_eq!(url_of(&pool, &creep(Some("other"))).await, expected);
        // The id is the better evidence when the two disagree.
        TrackMatch::put(&pool, &creep(None), &video("aaaaaaaaaaa", Some(0.9)))
            .await
            .unwrap();
        assert_eq!(url_of(&pool, &by_id).await, expected);
        let mut longer = creep(None);
        longer.duration = Some(Duration::from_secs(300));
        assert_eq!(url_of(&pool, &longer).await, None, "another recording");
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_match_goes_stale_after_30_days_and_a_guess_after_7(pool: PgPool) {
        let song = creep(None);
        for (score, fresh, old) in [(Some(0.6), 29, 31), (None, 6, 8)] {
            TrackMatch::put(&pool, &song, &video("XFkzRNyygfk", score))
                .await
                .unwrap();
            for (days, stale) in [(fresh, false), (old, true)] {
                age(&pool, days).await;
                let cached = TrackMatch::get(&pool, &song).await.unwrap().unwrap();
                assert_eq!(cached.stale, stale, "{score:?} at {days} days");
            }
        }
        // Found again, it is fresh again.
        TrackMatch::put(&pool, &song, &video("XFkzRNyygfk", Some(0.6)))
            .await
            .unwrap();
        assert!(!TrackMatch::get(&pool, &song).await.unwrap().unwrap().stale);
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_video_gone_twice_is_forgotten_for_every_song(pool: PgPool) {
        const GONE: &str = "https://youtu.be/XFkzRNyygfk";
        let song = creep(Some("70LcF31zb1H0PyJoS1Sx1r"));
        let found = video("XFkzRNyygfk", Some(0.9));
        TrackMatch::put(&pool, &song, &found).await.unwrap();
        let mut other = creep(None);
        other.title = "Another Song".into();
        TrackMatch::put(&pool, &other, &video("aaaaaaaaaaa", Some(0.9)))
            .await
            .unwrap();

        TrackMatch::missed(&pool, GONE).await.unwrap();
        assert!(url_of(&pool, &song).await.is_some(), "once may be a hiccup");
        // Matched again in between: it is back, so the count starts over.
        TrackMatch::put(&pool, &song, &found).await.unwrap();
        TrackMatch::missed(&pool, GONE).await.unwrap();
        assert!(url_of(&pool, &song).await.is_some());

        TrackMatch::missed(&pool, GONE).await.unwrap();
        assert_eq!(url_of(&pool, &song).await, None);
        assert_eq!(url_of(&pool, &creep(None)).await, None);
        assert!(url_of(&pool, &other).await.is_some(), "another video");
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn only_youtube_videos_are_kept(pool: PgPool) {
        let mut elsewhere = video("XFkzRNyygfk", Some(0.9));
        elsewhere.url = "https://soundcloud.com/a/b".into();
        TrackMatch::put(&pool, &creep(None), &elsewhere)
            .await
            .unwrap();
        assert_eq!(url_of(&pool, &creep(None)).await, None);
        TrackMatch::missed(&pool, "https://soundcloud.com/a/b")
            .await
            .unwrap();
    }
}
