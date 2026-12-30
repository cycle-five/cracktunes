//! People's queues as rows. See [`crate::music::shelf`].

use crate::{
    music::shelf::{Shelf, ShelfStore, StoredQueue},
    saved_song::SavedSong,
};
use async_trait::async_trait;
use crack_common::errors::CrackedError;
use serenity::all::{GuildId, UserId};
use sqlx::{types::Json, PgPool};

/// The `person_queue` table.
#[derive(Debug, Clone)]
pub struct PgShelfStore {
    pool: PgPool,
}

impl PgShelfStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ShelfStore for PgShelfStore {
    async fn load(&self, owner: UserId) -> Result<Vec<StoredQueue>, CrackedError> {
        let rows = sqlx::query!(
            r#"SELECT id, name, songs AS "songs!: Json<Vec<SavedSong>>", guild_id
               FROM person_queue WHERE owner_id = $1 ORDER BY place"#,
            owner.get() as i64
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| StoredQueue {
                id: r.id,
                name: r.name,
                songs: r.songs.0,
                // `GuildId::new` panics on 0.
                guild_id: r
                    .guild_id
                    .and_then(|id| u64::try_from(id).ok())
                    .filter(|&id| id != 0)
                    .map(GuildId::new),
            })
            .collect())
    }

    async fn save(&self, shelf: &Shelf) -> Result<(), CrackedError> {
        let owner = shelf.owner().get() as i64;
        let mut tx = self.pool.begin().await?;
        sqlx::query!("DELETE FROM person_queue WHERE owner_id = $1", owner)
            .execute(&mut *tx)
            .await?;
        for (place, queue) in (0_i32..).zip(shelf.stored()) {
            sqlx::query!(
                "INSERT INTO person_queue (id, owner_id, place, name, songs, guild_id)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                queue.id,
                owner,
                place,
                queue.name,
                Json(&queue.songs) as _,
                queue.guild_id.map(|id| id.get() as i64),
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::PgShelfStore;
    use crate::{
        music::shelf::{Shelf, ShelfStore, Slots, StoredQueue, Whereabouts, QUEUE_LIMIT},
        saved_song::SavedSong,
    };
    use serenity::all::{GuildId, UserId};
    use sqlx::PgPool;
    use std::{sync::Arc, time::Duration};
    use uuid::Uuid;

    static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../crack-core/test_migrations");

    const ME: UserId = UserId::new(7);
    const OTHER: UserId = UserId::new(8);
    const HERE: GuildId = GuildId::new(1);

    fn song(title: &str) -> SavedSong {
        SavedSong {
            link: Some(format!("https://example.invalid/{title}")),
            title: Some(title.to_owned()),
            duration: Some(Duration::from_millis(1234)),
            ..SavedSong::default()
        }
    }

    fn queue(name: Option<&str>, titles: &[&str], guild_id: Option<GuildId>) -> StoredQueue {
        StoredQueue {
            id: Uuid::new_v4(),
            name: name.map(str::to_owned),
            songs: titles.iter().map(|t| song(t)).collect(),
            guild_id,
        }
    }

    /// A shelf that stores as `rows`, which may have one active queue in front.
    fn shelf_of(owner: UserId, rows: &[StoredQueue]) -> Shelf {
        let active = rows.first().and_then(|q| q.guild_id);
        let mut shelf = Shelf::from_stored(owner, 5, rows.to_vec());
        if let Some(guild) = active {
            shelf.take(guild).unwrap();
        }
        shelf
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_shelf_reads_back_in_order(pool: PgPool) {
        let store = PgShelfStore::new(pool);
        assert_eq!(store.load(ME).await.unwrap(), vec![]);
        let rows = vec![
            queue(Some("now"), &["taken"], Some(HERE)),
            queue(None, &["b", "a"], None),
            queue(Some("old"), &[], None),
        ];
        store.save(&shelf_of(ME, &rows)).await.unwrap();
        assert_eq!(store.load(ME).await.unwrap(), rows);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_save_replaces_only_that_owners_rows(pool: PgPool) {
        let store = PgShelfStore::new(pool.clone());
        let mine = vec![queue(None, &["a"], None), queue(None, &["b"], None)];
        let theirs = vec![queue(Some("theirs"), &["c"], None)];
        store.save(&shelf_of(ME, &mine)).await.unwrap();
        store.save(&shelf_of(OTHER, &theirs)).await.unwrap();

        // The same ids in other places, one gone and one new.
        let next = vec![queue(None, &["d"], None), mine[1].clone()];
        store.save(&shelf_of(ME, &next)).await.unwrap();
        assert_eq!(store.load(ME).await.unwrap(), next);
        assert_eq!(store.load(OTHER).await.unwrap(), theirs);

        store.save(&shelf_of(ME, &[])).await.unwrap();
        assert_eq!(store.load(ME).await.unwrap(), vec![]);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM person_queue")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 1);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_save_that_fails_leaves_the_rows_as_they_were(pool: PgPool) {
        let store = PgShelfStore::new(pool);
        let theirs = vec![queue(None, &["c"], None)];
        let mine = vec![queue(None, &["a"], None)];
        store.save(&shelf_of(OTHER, &theirs)).await.unwrap();
        store.save(&shelf_of(ME, &mine)).await.unwrap();

        // The second row takes another owner's id, after the delete.
        let clash = vec![queue(None, &["d"], None), theirs[0].clone()];
        assert!(store.save(&shelf_of(ME, &clash)).await.is_err());
        assert_eq!(store.load(ME).await.unwrap(), mine);
    }

    async fn insert(pool: &PgPool, place: i32, songs: &str, guild_id: Option<i64>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO person_queue (id, owner_id, place, songs, guild_id)
             VALUES ($1, $2, $3, $4::jsonb, $5)",
        )
        .bind(id)
        .bind(ME.get() as i64)
        .bind(place)
        .bind(songs)
        .bind(guild_id)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn rows_load_by_place_however_they_were_written(pool: PgPool) {
        let last = insert(&pool, 2, "[]", None).await;
        let first = insert(&pool, 0, "[]", None).await;
        let middle = insert(&pool, 1, "[]", None).await;
        let loaded = PgShelfStore::new(pool).load(ME).await.unwrap();
        let ids: Vec<Uuid> = loaded.iter().map(|q| q.id).collect();
        assert_eq!(ids, [first, middle, last]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_song_stored_without_some_fields_loads(pool: PgPool) {
        insert(&pool, 0, r#"[{"title":"Creep"},{}]"#, None).await;
        let loaded = PgShelfStore::new(pool).load(ME).await.unwrap();
        let creep = SavedSong {
            title: Some("Creep".into()),
            ..SavedSong::default()
        };
        assert_eq!(loaded[0].songs, [creep, SavedSong::default()]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_server_id_that_cannot_be_one_reads_as_none(pool: PgPool) {
        insert(&pool, 0, "[]", Some(0)).await;
        insert(&pool, 1, "[]", Some(-1)).await;
        let loaded = PgShelfStore::new(pool).load(ME).await.unwrap();
        let guilds: Vec<_> = loaded.iter().map(|q| q.guild_id).collect();
        assert_eq!(guilds, [None, None]);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_row_that_was_active_is_found_with_its_server(pool: PgPool) {
        insert(&pool, 0, r#"[{"title":"Creep"}]"#, Some(1)).await;
        let slots = Slots::new(Arc::new(PgShelfStore::new(pool)), QUEUE_LIMIT);
        let guard = slots.open(ME).await.unwrap();
        let at = Whereabouts::Parked {
            songs: vec![SavedSong {
                title: Some("Creep".into()),
                ..SavedSong::default()
            }],
            was_in: Some(HERE),
            finishing: None,
        };
        assert_eq!(guard.slot().expect("loaded").at, at);
    }

    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    #[crack_test_macros::db_test(migrator = "MIGRATOR")]
    async fn a_committed_slot_outlives_its_guard(pool: PgPool) {
        let store = Arc::new(PgShelfStore::new(pool));
        let slots = Slots::new(store.clone(), QUEUE_LIMIT);
        let mut guard = slots.open(ME).await.unwrap();
        let id = guard.create(Some("mine".into())).unwrap().id;
        guard.add(id, vec![song("a")]).unwrap();
        assert!(guard.commit().await);
        guard.take(HERE).unwrap();
        assert!(guard.commit().await);
        drop(guard);

        let guard = slots.open(ME).await.unwrap();
        let slot = guard.slot().expect("held");
        assert_eq!((slot.id, slot.name.as_deref()), (id, Some("mine")));
        let at = Whereabouts::Active {
            guild: HERE,
            last: vec![song("a")],
        };
        assert_eq!(slot.at, at);
        let stored = store.load(ME).await.unwrap();
        assert_eq!((stored[0].id, stored[0].guild_id), (id, Some(HERE)));
    }
}
