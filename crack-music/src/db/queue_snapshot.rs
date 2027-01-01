//! A guild's music queue as rows, written at shutdown and claimed on the way
//! back up (#595). See `music::resume`.

use crate::music::view::Standing;
use serde::{Deserialize, Serialize};
use sqlx::{types::Json, PgPool};
use uuid::Uuid;

/// One queued track, as much as a rebuild needs: what `build_track` plays and
/// the queue shows, and who asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotTrack {
    pub url: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub duration_secs: Option<i64>,
    /// Who asked for it. Autoplay's picks are recorded as user 1 (`Some(1)`);
    /// `None` means the requester could not be read.
    pub requester: Option<i64>,
    /// Artwork link; rows written before this field existed read as `None`.
    #[serde(default)]
    pub thumbnail: Option<String>,
    /// The block (one request's tracks) it was queued in. Tracks sharing an id
    /// regroup into one block on restore, adjacent or not; rows written before
    /// blocks existed read as `None` and restore as a block of their own.
    #[serde(default)]
    pub block: Option<Uuid>,
    /// What the block was called.
    #[serde(default)]
    pub block_label: Option<String>,
    /// Who the block belongs to, encoded as `requester` is (1 is autoplay).
    #[serde(default)]
    pub block_owner: Option<i64>,
    /// Rows without it read as `Own`; a restore makes autoplay's `House`.
    #[serde(default)]
    pub standing: Standing,
    /// Of an own song: the queue it was part of, when it was one of the
    /// requester's active queues here.
    #[serde(default)]
    pub queue: Option<Uuid>,
    /// Why an own song may have no `queue`.
    #[serde(default)]
    pub note: QueueNote,
    /// Where in the song it is still to start: one waiting that was part-way
    /// through before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_at_ms: Option<i64>,
}

/// What a row says of an own song apart from [`SnapshotTrack::queue`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueNote {
    /// Nothing: a row written before queues were people's, or by a requester
    /// whose queues were never read.
    #[default]
    Unsaid,
    /// Which queue it was in could not be told; the requester's shelf has it.
    Unknown,
    /// It was in none of the requester's active queues here.
    Beside,
}

/// A guild's queue at shutdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub guild_id: i64,
    pub voice_channel_id: i64,
    pub text_channel_id: Option<i64>,
    pub status_channel_id: Option<i64>,
    pub status_message_id: Option<i64>,
    /// Of the current track.
    pub position_ms: i64,
    pub paused: bool,
    pub looping: bool,
    pub autoplay: bool,
    /// In play order, `[0]` the current track. Pending entries and played
    /// history are not saved. Play order, not storage order: in round-robin
    /// it is what keeps whose turn is next.
    pub tracks: Vec<SnapshotTrack>,
}

/// A claimed snapshot and how long ago it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedSnapshot {
    pub snapshot: QueueSnapshot,
    pub age_secs: i64,
}

/// Write every snapshot in one transaction. A guild already saved is replaced,
/// its clock restarted.
pub async fn save_all(pool: &PgPool, snapshots: &[QueueSnapshot]) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    for s in snapshots {
        sqlx::query!(
            r#"INSERT INTO queue_snapshot (
                   guild_id, voice_channel_id, text_channel_id, status_channel_id,
                   status_message_id, position_ms, paused, looping, autoplay, tracks
               )
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
               ON CONFLICT (guild_id) DO UPDATE SET
                   saved_at = now(),
                   voice_channel_id = EXCLUDED.voice_channel_id,
                   text_channel_id = EXCLUDED.text_channel_id,
                   status_channel_id = EXCLUDED.status_channel_id,
                   status_message_id = EXCLUDED.status_message_id,
                   position_ms = EXCLUDED.position_ms,
                   paused = EXCLUDED.paused,
                   looping = EXCLUDED.looping,
                   autoplay = EXCLUDED.autoplay,
                   tracks = EXCLUDED.tracks"#,
            s.guild_id,
            s.voice_channel_id,
            s.text_channel_id,
            s.status_channel_id,
            s.status_message_id,
            s.position_ms,
            s.paused,
            s.looping,
            s.autoplay,
            Json(&s.tracks) as _,
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Take the guild's snapshot out of the table, if it has one. The delete is
/// the claim: a second call -- the next gateway reconnect -- finds nothing.
pub async fn claim(pool: &PgPool, guild_id: i64) -> sqlx::Result<Option<ClaimedSnapshot>> {
    let row = sqlx::query!(
        r#"DELETE FROM queue_snapshot WHERE guild_id = $1
           RETURNING guild_id, voice_channel_id, text_channel_id, status_channel_id,
                     status_message_id, position_ms, paused, looping, autoplay,
                     tracks AS "tracks!: Json<Vec<SnapshotTrack>>",
                     EXTRACT(EPOCH FROM now() - saved_at)::BIGINT AS "age_secs!""#,
        guild_id
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| ClaimedSnapshot {
        snapshot: QueueSnapshot {
            guild_id: r.guild_id,
            voice_channel_id: r.voice_channel_id,
            text_channel_id: r.text_channel_id,
            status_channel_id: r.status_channel_id,
            status_message_id: r.status_message_id,
            position_ms: r.position_ms,
            paused: r.paused,
            looping: r.looping,
            autoplay: r.autoplay,
            tracks: r.tracks.0,
        },
        age_secs: r.age_secs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../crack-core/test_migrations");

    fn track(n: i64, requester: Option<i64>) -> SnapshotTrack {
        SnapshotTrack {
            url: format!("https://www.youtube.com/watch?v=t{n}"),
            title: Some(format!("song {n}")),
            artist: None,
            duration_secs: Some(200 + n),
            requester,
            thumbnail: None,
            block: None,
            block_label: None,
            block_owner: None,
            standing: Standing::Own,
            queue: None,
            note: QueueNote::Unsaid,
            start_at_ms: None,
        }
    }

    fn snapshot(guild_id: i64) -> QueueSnapshot {
        let in_block = |mut t: SnapshotTrack| {
            t.block = Some(Uuid::from_u128(5));
            t.block_label = Some("a playlist".into());
            t.block_owner = Some(100);
            t
        };
        QueueSnapshot {
            guild_id,
            voice_channel_id: 10,
            text_channel_id: Some(20),
            status_channel_id: Some(20),
            status_message_id: Some(500),
            position_ms: 61_500,
            paused: true,
            looping: false,
            autoplay: true,
            tracks: vec![
                in_block(track(0, Some(100))),
                track(1, None),
                in_block(track(2, Some(300))),
            ],
        }
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_saved_snapshot_comes_back_whole_and_in_order(pool: PgPool) -> sqlx::Result<()> {
        save_all(&pool, &[snapshot(1), snapshot(2)]).await?;
        let got = claim(&pool, 1).await?.expect("saved");
        assert_eq!(got.snapshot, snapshot(1));
        assert!(got.age_secs < 5);
        Ok(())
    }

    /// Review Focus 1: `on_guild_create` runs again on every reconnect.
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_snapshot_is_claimed_once(pool: PgPool) -> sqlx::Result<()> {
        save_all(&pool, &[snapshot(1)]).await?;
        assert!(claim(&pool, 1).await?.is_some());
        assert!(claim(&pool, 1).await?.is_none());
        assert!(claim(&pool, 99).await?.is_none(), "never saved");
        Ok(())
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_second_save_replaces_the_first_and_restarts_the_clock(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        save_all(&pool, &[snapshot(1)]).await?;
        sqlx::query("UPDATE queue_snapshot SET saved_at = now() - interval '400 seconds'")
            .execute(&pool)
            .await?;
        let mut newer = snapshot(1);
        newer.tracks.truncate(1);
        newer.paused = false;
        save_all(&pool, &[newer.clone()]).await?;
        let got = claim(&pool, 1).await?.expect("saved");
        assert_eq!(got.snapshot, newer);
        assert!(got.age_secs < 5, "saved_at was reset");
        Ok(())
    }

    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn the_claim_reports_how_long_ago_it_was_saved(pool: PgPool) -> sqlx::Result<()> {
        save_all(&pool, &[snapshot(1)]).await?;
        sqlx::query("UPDATE queue_snapshot SET saved_at = now() - interval '400 seconds'")
            .execute(&pool)
            .await?;
        let got = claim(&pool, 1).await?.expect("saved");
        assert!((400..410).contains(&got.age_secs), "{}", got.age_secs);
        Ok(())
    }

    #[test]
    fn a_track_round_trips_through_json() {
        let t = track(3, Some(7));
        let back: SnapshotTrack =
            serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
    }

    /// Rolling back: v0.65.0 reads the fields it knows and passes over the
    /// rest, and a row without them reads as one that says nothing.
    #[test]
    fn a_row_reads_both_ways_across_a_rollback() {
        #[derive(Deserialize)]
        struct Before {
            url: String,
            requester: Option<i64>,
        }
        let mut t = track(3, Some(7));
        t.queue = Some(Uuid::from_u128(9));
        t.note = QueueNote::Beside;
        t.start_at_ms = Some(70_000);
        let written = serde_json::to_string(&t).unwrap();
        let back: Before = serde_json::from_str(&written).unwrap();
        assert_eq!((back.url, back.requester), (t.url.clone(), t.requester));
        assert_eq!(serde_json::from_str::<SnapshotTrack>(&written).unwrap(), t);
        let old = r#"{"url":"u","title":null,"artist":null,"duration_secs":null,"requester":7}"#;
        let row: SnapshotTrack = serde_json::from_str(old).unwrap();
        assert_eq!(
            (row.queue, row.note, row.start_at_ms),
            (None, QueueNote::Unsaid, None)
        );
    }

    /// A row as written before blocks existed.
    #[test]
    fn an_old_row_without_block_fields_loads() {
        let old = r#"[{"url":"https://www.youtube.com/watch?v=t0","title":"song 0",
            "artist":null,"duration_secs":200,"requester":100}]"#;
        let rows: Vec<SnapshotTrack> = serde_json::from_str(old).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].requester, Some(100));
        assert_eq!(rows[0].block, None);
        assert_eq!(rows[0].block_label, None);
        assert_eq!(rows[0].block_owner, None);
    }

    #[test]
    fn the_block_fields_round_trip_through_json() {
        let mut t = track(3, Some(7));
        t.block = Some(Uuid::from_u128(9));
        t.block_label = Some("a playlist".into());
        t.block_owner = Some(1);
        let back: SnapshotTrack =
            serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
    }
}
