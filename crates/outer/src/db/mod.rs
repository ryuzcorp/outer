//! The platform database: one SQLite file, migrated at boot.

use std::path::Path;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;

/// Open (creating if missing) the platform database at `path` and apply every
/// pending migration from `migrations/`.
pub async fn open(path: &Path) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        // `INSERT OR REPLACE` deletes the conflicting row only when recursive
        // triggers are on; without this a REPLACE could bypass the append-only
        // `BEFORE DELETE` guards on the migration journal. Set it on every
        // pooled connection, not just the first.
        .pragma("recursive_triggers", "ON")
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Open a private in-memory database and apply every migration from
/// `migrations/`: the test equivalent of [`open`] when no file path is
/// needed. `sqlite::memory:` mints a unique `file:sqlx-in-memory-N` URI per
/// pool, so parallel tests stay isolated while the pool's own connections
/// share one database. Nothing touches `$TMPDIR`; nothing to clean up.
#[cfg(test)]
pub async fn open_ephemeral() -> anyhow::Result<SqlitePool> {
    use std::str::FromStr as _;
    let options = SqliteConnectOptions::from_str("sqlite::memory:")?
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        // Same recursive-triggers guarantee as [`open`]: `INSERT OR REPLACE`
        // must not bypass the append-only `BEFORE DELETE` journal guards.
        .pragma("recursive_triggers", "ON")
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reopening_applies_migrations_once_and_enforces_foreign_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outer.sqlite");

        let pool = open(&path).await.unwrap();
        sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('a1', 'ana@example.com', 0, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let pool = open(&path).await.unwrap();
        let (emails,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM user")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            emails, 1,
            "a reopen keeps data and does not re-run migrations"
        );

        let orphan = sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) VALUES ('p1', 'grocery', 'nobody', 200000, 0, 0)",
        )
        .execute(&pool)
        .await;
        assert!(orphan.is_err(), "an app must reference an existing user");

        let violations: Vec<(i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(
            violations.is_empty(),
            "a fresh database has no foreign-key violations: {violations:?}"
        );
    }

    /// Migration 0023 on a populated pre-0023 database: every existing row
    /// keeps its native identity (native and already-hosted alike), child
    /// rows survive the table rebuild, and only new hosted creates may store
    /// NULL identity — several of them, because the UNIQUE index allows many
    /// NULLs.
    #[tokio::test]
    async fn hosted_identity_migration_keeps_identities_and_children() {
        use sqlx::sqlite::SqliteConnection;
        use sqlx::Connection;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outer.sqlite");
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(true);
        let mut conn = SqliteConnection::connect_with(&options).await.unwrap();

        // The schema as it stood before 0023, from the repository's own
        // migration files (they are the fixture; none before 0023 is
        // no-transaction, so each applies as one batch).
        let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let mut files: Vec<_> = std::fs::read_dir(&migrations)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".sql") && name < "0023")
            })
            .collect();
        files.sort();
        assert_eq!(files.len(), 22, "apply every migration before 0023");
        for file in &files {
            let sql = std::fs::read_to_string(file).unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&mut conn)
                .await
                .unwrap();
        }

        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1', 'ana@example.com', 0, 0, 0)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        // A native row and a hosted row created before 0023: both hold a uid
        // and ports (the hosted one may be an in-flight move's adopted
        // source, so its identity is still needed for rollback).
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             platform, noite_project_id, last_activity_at, created_at) \
             VALUES ('a-native', 'native', 'u1', 10001, 18001, 18002, 'native', NULL, 0, 0), \
                    ('a-hosted', 'hosted', 'u1', 10002, 18003, 18004, 'noite', 'h-1', 0, 0)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at) VALUES \
             ('d-native', 'a-native', 'aaaaaaaa', 'success', 0), \
             ('d-hosted', 'a-hosted', 'bbbbbbbb', 'success', 0)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_secret (app_id, name, value_enc, updated_at) VALUES \
             ('a-native', 'KEY', x'00', 0), ('a-hosted', 'KEY', x'01', 0)",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let sql = std::fs::read_to_string(migrations.join("0023_app_hosted_identity.sql")).unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap();

        type AppIdentity = (String, Option<i64>, Option<i64>, Option<i64>, String);
        let rows: Vec<AppIdentity> =
            sqlx::query_as("SELECT id, uid, port, internal_port, platform FROM app ORDER BY id")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "a-hosted".to_string(),
                    Some(10002),
                    Some(18003),
                    Some(18004),
                    "noite".to_string()
                ),
                (
                    "a-native".to_string(),
                    Some(10001),
                    Some(18001),
                    Some(18002),
                    "native".to_string()
                ),
            ],
            "existing rows keep the identity they were created with"
        );
        let (deploys, secrets): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM deploy), (SELECT COUNT(*) FROM app_secret)",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!((deploys, secrets), (2, 2), "the rebuild keeps child rows");
        let violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(
            violations.is_empty(),
            "no child was orphaned: {violations:?}"
        );
        let indexes: Vec<(String,)> = sqlx::query_as("SELECT name FROM pragma_index_list('app')")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        let names: Vec<&str> = indexes.iter().map(|(name,)| name.as_str()).collect();
        assert!(
            names.contains(&"app_owner"),
            "owner index recreated: {names:?}"
        );
        assert!(
            names.contains(&"app_lifecycle_owner"),
            "lifecycle index recreated: {names:?}"
        );

        // New hosted creates insert NULL identity; two of them coexist.
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             platform, last_activity_at, created_at) VALUES \
             ('n1', 'new-one', 'u1', NULL, NULL, NULL, 'noite', 0, 0), \
             ('n2', 'new-two', 'u1', NULL, NULL, NULL, 'noite', 0, 0)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let (nulls,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM app WHERE uid IS NULL AND port IS NULL")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(nulls, 2, "UNIQUE allows several NULL identities");
        // A native uid is still unique.
        let duplicate = sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) \
             VALUES ('n3', 'new-three', 'u1', 10001, 0, 0)",
        )
        .execute(&mut conn)
        .await;
        assert!(duplicate.is_err(), "native uids stay unique");
    }
}
