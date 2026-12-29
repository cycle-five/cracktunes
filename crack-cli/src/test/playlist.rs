#[cfg(test)]
mod test {
    use crack_core::db::playlist::{ListName, Playlist, Saver};
    use sqlx::PgPool;
    use std::env;

    pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../crack-core/test_migrations");

    /// Point the db-tests at a database when nothing else has.
    ///
    /// 🪤 This was a `#[test]`, which made it a race rather than setup: the
    /// test harness runs tests on threads in no guaranteed order, so whether
    /// `DATABASE_URL` was set before another test read it was luck, and
    /// `set_var` alongside concurrent readers is unsound besides. A ctor runs
    /// once, before `main`, before any test thread exists.
    #[ctor::ctor(unsafe)]
    fn set_env() {
        // Kept in step with crack-core's copy by hand: the helper there lives
        // in a `#[cfg(test)]` module, which does not exist for other crates.
        const TEST_DATABASE_URL: &str =
            "postgresql://postgres:mysecretpassword@localhost:5432/postgres";
        match env::var("DATABASE_URL") {
            Ok(url) if !url.trim().is_empty() => {},
            _ => env::set_var("DATABASE_URL", TEST_DATABASE_URL),
        }
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    #[cfg_attr(
        not(feature = "db-tests"),
        ignore = "needs a postgres at DATABASE_URL; enable the db-tests feature"
    )]
    async fn a_deleted_playlist_is_gone(pool: PgPool) {
        let by = Saver {
            user: 1,
            username: "listener".to_owned(),
            guild: 2,
            channel: 3,
        };
        let name = ListName::parse("Test Playlist").expect("a good name");
        let made = Playlist::create(&pool, &by, &name, &[])
            .await
            .expect("Failed to create playlist");
        assert!(made.is_some());

        let deleted = Playlist::delete(&pool, by.user, name.as_str())
            .await
            .expect("Failed to delete playlist");
        assert_eq!(deleted, made);

        let found = Playlist::find(&pool, by.user, name.as_str())
            .await
            .expect("Failed to look for the playlist");
        assert_eq!(found, None);
    }
}
