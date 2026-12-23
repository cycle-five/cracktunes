//! What Guess the Statistic reads: each member's queueing history in one
//! guild, added up from `play_log` and `queue_audit`, and whether the guild
//! allows the mode at all (`gp_stats_guild`).
//!
//! Neither table is written by a game, so nothing here can give away a running
//! `/aa` game's songs. `queue_audit` does hold the game's own moves; those rows
//! are left out, as nobody chose to skip or shuffle by them.

use serenity::all::{GuildId, UserId};
use sqlx::PgPool;
use std::collections::HashMap;

/// A song or artist, and how many times it was queued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Counted {
    pub name: String,
    pub times: i64,
}

/// One member's history in one guild. Zero or `None` where there is none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemberStats {
    /// Songs queued, repeats included.
    pub songs: i64,
    /// The length of those songs together; one of unknown length counts 0.
    pub seconds: i64,
    /// Different artists. For a YouTube video that is the uploader.
    pub artists: i64,
    pub top_artist: Option<Counted>,
    pub top_song: Option<Counted>,
    /// The hour of the day (0 to 23, UTC) they queue most in, with its songs.
    pub top_hour: Option<(i32, i64)>,
    /// The most days in a row (UTC) with a song queued.
    pub streak_days: i64,
    pub first_song: Option<String>,
    pub skips: i64,
    pub shuffles: i64,
    pub clears: i64,
    pub pauses: i64,
}

/// Does the guild allow Guess the Statistic? No row means no.
pub async fn allowed(pool: &PgPool, guild: GuildId) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM gp_stats_guild WHERE guild_id = $1) AS "allowed!""#,
        guild.get() as i64,
    )
    .fetch_one(pool)
    .await
}

/// Turn the mode on or off for a guild. `by` is kept while it is on.
pub async fn set_allowed(
    pool: &PgPool,
    guild: GuildId,
    by: UserId,
    allow: bool,
) -> sqlx::Result<()> {
    if allow {
        sqlx::query!(
            "INSERT INTO gp_stats_guild (guild_id, allowed_by) VALUES ($1, $2)
             ON CONFLICT (guild_id) DO NOTHING",
            guild.get() as i64,
            by.get() as i64,
        )
        .execute(pool)
        .await?;
    } else {
        sqlx::query!(
            "DELETE FROM gp_stats_guild WHERE guild_id = $1",
            guild.get() as i64,
        )
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The history of `members` in `guild`. A member with none is left out.
///
/// The reads share one transaction with a statement timeout, as the dashboard's
/// history search does: `play_log` has no guild index, and dropping a sqlx
/// future does not stop its statement. It is longer than that search's, as the
/// command has already told Discord to wait.
///
/// 🪤 `play_log.created_at` is a `TIMESTAMP` holding UTC, so the hours and days
/// here are UTC ones.
pub async fn member_stats(
    pool: &PgPool,
    guild: GuildId,
    members: &[UserId],
) -> sqlx::Result<HashMap<UserId, MemberStats>> {
    let guild = guild.get() as i64;
    let members: Vec<i64> = members.iter().map(|m| m.get() as i64).collect();
    let mut out: HashMap<UserId, MemberStats> = HashMap::new();
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '5000ms'")
        .execute(&mut *tx)
        .await?;

    let totals = sqlx::query!(
        r#"SELECT p.user_id,
                  count(*) AS "songs!",
                  coalesce(sum(m.duration), 0)::bigint AS "seconds!"
           FROM play_log p
           JOIN metadata m ON m.id = p.metadata_id
           WHERE p.guild_id = $1 AND p.user_id = ANY($2)
           GROUP BY p.user_id"#,
        guild,
        &members,
    )
    .fetch_all(&mut *tx)
    .await?;
    for r in totals {
        let stats = out.entry(user(r.user_id)).or_default();
        stats.songs = r.songs;
        stats.seconds = r.seconds;
    }

    // YouTube Music names an artist's own channel "Artist - Topic". The "C"
    // collation is for speed: on a long history these sorts are most of the work.
    let artists = sqlx::query!(
        r#"SELECT DISTINCT ON (user_id) user_id, name AS "name!", times AS "times!",
                  count(*) OVER (PARTITION BY user_id) AS "artists!"
           FROM (SELECT user_id, min(artist) AS name, count(*) AS times
                 FROM (SELECT p.user_id,
                              (CASE WHEN right(m.artist, 8) = ' - Topic'
                                    THEN left(m.artist, -8)
                                    ELSE m.artist END) COLLATE "C" AS artist
                       FROM play_log p
                       JOIN metadata m ON m.id = p.metadata_id
                       WHERE p.guild_id = $1 AND p.user_id = ANY($2) AND m.artist <> '') n
                 GROUP BY user_id, lower(artist)) t
           ORDER BY user_id, times DESC, name"#,
        guild,
        &members,
    )
    .fetch_all(&mut *tx)
    .await?;
    for r in artists {
        let stats = out.entry(user(r.user_id)).or_default();
        stats.artists = r.artists;
        stats.top_artist = Some(Counted {
            name: r.name,
            times: r.times,
        });
    }

    let songs = sqlx::query!(
        r#"SELECT DISTINCT ON (user_id) user_id, name AS "name!", times AS "times!"
           FROM (SELECT p.user_id, min(m.title COLLATE "C") AS name, count(*) AS times
                 FROM play_log p
                 JOIN metadata m ON m.id = p.metadata_id
                 WHERE p.guild_id = $1 AND p.user_id = ANY($2)
                   AND m.title <> '' AND m.source_url IS NOT NULL
                 GROUP BY p.user_id, m.source_url COLLATE "C") t
           ORDER BY user_id, times DESC, name"#,
        guild,
        &members,
    )
    .fetch_all(&mut *tx)
    .await?;
    for r in songs {
        out.entry(user(r.user_id)).or_default().top_song = Some(Counted {
            name: r.name,
            times: r.times,
        });
    }

    let hours = sqlx::query!(
        r#"SELECT DISTINCT ON (user_id) user_id, hour AS "hour!", times AS "times!"
           FROM (SELECT user_id, extract(hour FROM created_at)::int AS hour, count(*) AS times
                 FROM play_log
                 WHERE guild_id = $1 AND user_id = ANY($2)
                 GROUP BY 1, 2) t
           ORDER BY user_id, times DESC, hour"#,
        guild,
        &members,
    )
    .fetch_all(&mut *tx)
    .await?;
    for r in hours {
        out.entry(user(r.user_id)).or_default().top_hour = Some((r.hour, r.times));
    }

    // Within a run of consecutive days, the day minus its rank is constant.
    let streaks = sqlx::query!(
        r#"SELECT user_id, max(days) AS "days!"
           FROM (SELECT user_id, count(*) AS days
                 FROM (SELECT user_id,
                              day - (row_number() OVER (PARTITION BY user_id ORDER BY day))::int
                                  AS run
                       FROM (SELECT DISTINCT user_id, created_at::date AS day
                             FROM play_log
                             WHERE guild_id = $1 AND user_id = ANY($2)) d) r
                 GROUP BY user_id, run) s
           GROUP BY user_id"#,
        guild,
        &members,
    )
    .fetch_all(&mut *tx)
    .await?;
    for r in streaks {
        out.entry(user(r.user_id)).or_default().streak_days = r.days;
    }

    let firsts = sqlx::query!(
        r#"SELECT DISTINCT ON (p.user_id) p.user_id, m.title
           FROM play_log p
           JOIN metadata m ON m.id = p.metadata_id
           WHERE p.guild_id = $1 AND p.user_id = ANY($2)
           ORDER BY p.user_id, p.created_at, p.id"#,
        guild,
        &members,
    )
    .fetch_all(&mut *tx)
    .await?;
    for r in firsts {
        out.entry(user(r.user_id)).or_default().first_song = r.title.filter(|t| !t.is_empty());
    }

    // `/skip N` logs a `clear` for the songs it passes over, then the `skip`.
    let actions = sqlx::query!(
        r#"SELECT actor_user_id AS "user_id!",
                  count(*) FILTER (WHERE action = 'skip') AS "skips!",
                  count(*) FILTER (WHERE action = 'shuffle') AS "shuffles!",
                  count(*) FILTER (WHERE action = 'clear' AND command !~ '(^| )skip$')
                      AS "clears!",
                  count(*) FILTER (WHERE action = 'pause') AS "pauses!"
           FROM queue_audit
           WHERE guild_id = $1 AND actor_user_id = ANY($2)
             AND split_part(command, ' ', 1) NOT IN ('aa', 'auxanonymous', 'gp')
           GROUP BY actor_user_id"#,
        guild,
        &members,
    )
    .fetch_all(&mut *tx)
    .await?;
    for r in actions {
        let stats = out.entry(user(r.user_id)).or_default();
        stats.skips = r.skips;
        stats.shuffles = r.shuffles;
        stats.clears = r.clears;
        stats.pauses = r.pauses;
    }
    // Read-only: nothing to commit.
    tx.rollback().await?;
    Ok(out)
}

/// The ids come back from rows picked by `members`, which were `UserId`s.
fn user(id: i64) -> UserId {
    UserId::new(id as u64)
}

#[cfg(test)]
mod test {
    use super::*;

    pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../crack-core/test_migrations");

    const G: GuildId = GuildId::new(1);
    const A: UserId = UserId::new(1);
    const B: UserId = UserId::new(2);
    const C: UserId = UserId::new(3);

    async fn song(pool: &PgPool, title: &str, artist: Option<&str>, secs: i64) -> i32 {
        sqlx::query_scalar(
            "INSERT INTO metadata (title, artist, source_url, duration)
             VALUES ($1, $2, 'https://y/' || $1, $3) RETURNING id",
        )
        .bind(title)
        .bind(artist)
        .bind(secs)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn queued(pool: &PgPool, user: UserId, guild: i64, song: i32, at: &str) {
        sqlx::query(
            "INSERT INTO play_log (user_id, guild_id, metadata_id, created_at)
             VALUES ($1, $2, $3, $4::timestamp)",
        )
        .bind(user.get() as i64)
        .bind(guild)
        .bind(song)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn acted(pool: &PgPool, user: UserId, guild: i64, command: &str, action: &str) {
        sqlx::query(
            "INSERT INTO queue_audit (at, guild_id, actor_user_id, source, command, action, detail)
             VALUES (now(), $1, $2, 'slash', $3, $4, '{}')",
        )
        .bind(guild)
        .bind(user.get() as i64)
        .bind(command)
        .bind(action)
        .execute(pool)
        .await
        .unwrap();
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_guild_is_off_until_it_is_turned_on(pool: PgPool) {
        let other = GuildId::new(2);
        assert!(!allowed(&pool, G).await.unwrap(), "off by default");
        set_allowed(&pool, G, A, true).await.unwrap();
        set_allowed(&pool, G, B, true).await.unwrap();
        assert!(allowed(&pool, G).await.unwrap());
        assert!(!allowed(&pool, other).await.unwrap(), "one guild's choice");
        set_allowed(&pool, G, A, false).await.unwrap();
        assert!(!allowed(&pool, G).await.unwrap());
        set_allowed(&pool, G, A, false).await.unwrap();
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_members_history_is_added_up_for_this_guild_only(pool: PgPool) {
        sqlx::query(
            "INSERT INTO guild_settings (guild_id, guild_name, prefix) VALUES (2, 'two', 'r!')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let one = song(&pool, "One", Some("ABBA - Topic"), 100).await;
        let two = song(&pool, "Two", Some("abba"), 200).await;
        let three = song(&pool, "Three", Some("Zed"), 0).await;
        let four = song(&pool, "Four", None, 50).await;
        // A run of two days, a gap, then a run of three.
        queued(&pool, A, 1, three, "2026-01-01 05:10").await;
        queued(&pool, A, 1, one, "2026-01-02 22:00").await;
        queued(&pool, A, 1, one, "2026-01-05 22:15").await;
        queued(&pool, A, 1, two, "2026-01-06 22:59").await;
        queued(&pool, A, 1, four, "2026-01-07 01:00").await;
        queued(&pool, B, 1, two, "2026-01-01 00:00").await;
        // Another guild, and a member nobody asked about.
        queued(&pool, A, 2, three, "2025-01-01 00:00").await;
        queued(&pool, C, 1, three, "2025-01-01 00:00").await;
        for (command, action) in [
            ("skip", "skip"),
            ("skip", "clear"),
            ("dashboard skip", "clear"),
            ("button skip", "skip"),
            ("clear", "clear"),
            ("shuffle", "shuffle"),
            ("pause", "pause"),
            // The game's own moves are nobody's habit.
            ("aa skip", "skip"),
            ("auxanonymous skip", "skip"),
            ("gp skip", "skip"),
        ] {
            acted(&pool, A, 1, command, action).await;
        }
        acted(&pool, A, 2, "skip", "skip").await;

        let got = member_stats(&pool, G, &[A, B]).await.unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[&A],
            MemberStats {
                songs: 5,
                seconds: 450,
                artists: 2,
                top_artist: Some(Counted {
                    name: "ABBA".into(),
                    times: 3
                }),
                top_song: Some(Counted {
                    name: "One".into(),
                    times: 2
                }),
                top_hour: Some((22, 3)),
                streak_days: 3,
                first_song: Some("Three".into()),
                skips: 2,
                shuffles: 1,
                clears: 1,
                pauses: 1,
            }
        );
        assert_eq!((got[&B].songs, got[&B].skips), (1, 0));
        assert!(member_stats(&pool, G, &[]).await.unwrap().is_empty());
    }
}
