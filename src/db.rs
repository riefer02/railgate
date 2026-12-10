use std::time::Duration;

use sqlx::{
    Executor as _, PgPool,
    migrate::{Migrate as _, MigrateError, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::config::{DatabaseConfig, SecretString};

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// A unique-constraint race: another writer inserted the same key first.
/// Shared so the control plane and the credential store agree on one
/// definition instead of reaching into each other's adapter.
pub(crate) fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|database| database.is_unique_violation())
}

pub async fn connect(config: &DatabaseConfig) -> Result<PgPool, sqlx::Error> {
    let options = config
        .url
        .expose()
        .parse::<PgConnectOptions>()?;

    pool_options(config)
        .max_connections(config.max_connections)
        .min_connections(config.min_connections)
        .connect_with(options)
        .await
}

/// A one-connection pool for schema commands. Migrations need no serving
/// configuration, so the Job that runs them can mount only the database URL.
pub async fn connect_for_migrations(url: &SecretString) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(10))
        .connect(url.expose())
        .await
}

pub fn maintenance_pool(config: &DatabaseConfig) -> Result<PgPool, sqlx::Error> {
    Ok(pool_options(config)
        .max_connections(2)
        .connect_lazy_with(
            config
                .url
                .expose()
                .parse::<PgConnectOptions>()?,
        ))
}

/// A single-connection, read-only pool for the gateway's one sanctioned
/// cross-service read (the runtime completion feed). It reuses the standard
/// deadlines and forces read-only transactions on every connection.
pub fn runtime_read_pool(url: &SecretString) -> Result<PgPool, sqlx::Error> {
    Ok(PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Some(Duration::from_secs(600)))
        .max_lifetime(Some(Duration::from_secs(1_800)))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::raw_sql(
                    "SET default_transaction_read_only = on; \
                     SET statement_timeout = '15s'; \
                     SET lock_timeout = '3s'; \
                     SET idle_in_transaction_session_timeout = '30s'",
                )
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect_lazy_with(url.expose().parse()?))
}

fn pool_options(config: &DatabaseConfig) -> PgPoolOptions {
    PgPoolOptions::new()
        .acquire_timeout(config.acquire_timeout)
        .idle_timeout(Some(Duration::from_secs(600)))
        .max_lifetime(Some(Duration::from_secs(1_800)))
        .after_connect(|connection, _| Box::pin(async move {
            sqlx::raw_sql("SET statement_timeout = '15s'; SET lock_timeout = '3s'; SET idle_in_transaction_session_timeout = '30s'")
                .execute(connection).await?;
            Ok(())
        }))
}

/// Applies embedded migrations. Forward-only; safe to run on every boot.
pub async fn migrate(pool: &PgPool) -> Result<(), MigrateError> {
    // Drop this connection after the migration so DDL deadlines cannot leak
    // into the serving pool. Bound the migration advisory lock as well.
    let mut connection = pool.acquire().await?.detach();
    connection
        .execute(sqlx::raw_sql(
            "SET statement_timeout = '5min'; SET lock_timeout = '5s'",
        ))
        .await?;
    MIGRATOR.run(&mut connection).await
}

pub async fn verify_schema(pool: &PgPool) -> Result<(), MigrateError> {
    let mut transaction = pool.begin().await?;
    transaction
        .execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let connection = &mut *transaction;
    if let Some(dirty) = connection
        .dirty_version("_sqlx_migrations")
        .await?
    {
        return Err(MigrateError::Dirty(dirty));
    }
    let applied = connection
        .list_applied_migrations("_sqlx_migrations")
        .await?;
    let mut expected = MIGRATOR
        .iter()
        .filter(|entry| entry.migration_type.is_up_migration());
    for actual in applied {
        let entry = expected
            .next()
            .filter(|entry| entry.version == actual.version)
            .ok_or(MigrateError::VersionMissing(actual.version))?;
        if entry.checksum != actual.checksum {
            return Err(MigrateError::VersionMismatch(actual.version));
        }
    }
    if let Some(entry) = expected.next() {
        return Err(MigrateError::VersionNotPresent(entry.version));
    }
    transaction.commit().await?;
    Ok(())
}

pub async fn ping(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1")
        .execute(pool)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn serving_connections_bound_sql_and_verify_existing_migrations() {
        let Some(existing) = crate::testing::pg_pool().await else {
            return;
        };
        verify_schema(&existing).await.unwrap();
        let url = std::env::var("DATABASE_URL").unwrap();
        let mut settings = crate::testing::config().database;
        settings.url = crate::config::SecretString::new(url);
        let pool = connect(&settings).await.unwrap();
        let statement: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        let lock: String = sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(statement, "15s");
        assert_eq!(lock, "3s");
    }
}
