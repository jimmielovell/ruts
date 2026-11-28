use crate::store::postgres::{CleanupGuard, PostgresStore, Queries};
use crate::store::{Error, validate_identifier};
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::Arc;
use std::time::Duration;

const PG_MAX_IDENTIFIER_LEN: usize = 63;

/// A builder for creating a [`PostgresStore`].
///
/// This allows customizing the table name, schema name, and cleanup interval
/// for session storage.
#[derive(Debug)]
pub struct PostgresStoreBuilder {
    pool: PgPool,
    table_name: String,
    create_table: bool,
    schema_name: Option<String>,
    cleanup_interval: Option<Duration>,
}

impl PostgresStoreBuilder {
    /// Creates a new builder with a database pool and default settings.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            table_name: "t_sessions".to_string(),
            create_table: false,
            schema_name: None,
            cleanup_interval: None,
        }
    }

    /// Create the session table (and schema, if configured) on `build()`.
    ///
    /// Defaults to `false`. Enable for development or when no external
    /// migration system manages the schema.
    pub fn create_table(mut self, create: bool) -> Self {
        self.create_table = create;
        self
    }

    /// Sets a custom table name for the session store. Defaults to `"t_sessions"`.
    pub fn table_name(mut self, table_name: impl Into<String>) -> Result<Self, Error> {
        let name = table_name.into();
        validate_identifier(&name, PG_MAX_IDENTIFIER_LEN)?;
        self.table_name = name;
        Ok(self)
    }

    /// Sets a custom schema name for the session store.
    pub fn schema_name(mut self, schema_name: impl Into<String>) -> Result<Self, Error> {
        let name = schema_name.into();
        validate_identifier(&name, PG_MAX_IDENTIFIER_LEN)?;
        self.schema_name = Some(name);
        Ok(self)
    }

    /// Sets the interval for the background task that cleans up expired sessions.
    ///
    /// If not set, the cleanup task defaults to running every 5 minutes.
    pub fn cleanup_interval(mut self, interval: Duration) -> Self {
        self.cleanup_interval = Some(interval);
        self
    }

    /// Builds the [`PostgresStore`], creating the schema and table if configured.
    pub async fn build(self) -> Result<PostgresStore, Error> {
        let table_name = if let Some(schema) = &self.schema_name {
            format!("\"{schema}\".\"{}\"", self.table_name)
        } else {
            format!("\"{}\"", self.table_name)
        };

        if self.create_table {
            if let Some(schema) = &self.schema_name {
                sqlx::query(AssertSqlSafe(format!(
                    "create schema if not exists \"{schema}\""
                )))
                .execute(&self.pool)
                .await?;
            }

            // Primary key (session_id, field) already indexes lookups by session_id.
            sqlx::raw_sql(AssertSqlSafe(format!(
                r#"
                create table if not exists {table_name} (
                    session_id text not null,
                    field text not null,
                    value bytea not null,
                    hot_cache_ttl bigint,
                    expires_at timestamptz not null,
                    primary key (session_id, field)
                );

                create index if not exists idx_sessions_expires_at on {table_name}(expires_at);
                "#
            )))
            .execute(&self.pool)
            .await?;
        }

        let queries = Arc::new(Queries::new(&table_name));
        let pool = self.pool.clone();
        let cleanup_query = queries.cleanup_expired.clone();
        let interval = self.cleanup_interval.unwrap_or(Duration::from_secs(60 * 5));

        let cleanup_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                ticker.tick().await;
                let _ = sqlx::query(cleanup_query.clone()).execute(&pool).await;
            }
        });

        Ok(PostgresStore {
            pool: self.pool,
            queries,
            _cleanup: Arc::new(CleanupGuard(cleanup_task)),
        })
    }
}
