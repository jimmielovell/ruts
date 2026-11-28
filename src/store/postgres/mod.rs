mod store_builder;
pub use store_builder::*;

use crate::Id;
#[cfg(feature = "layered-store")]
use crate::store::clamp_hot_ttl;
use crate::store::{Error, SessionMap, SessionStore, Ttl, deserialize_value, serialize_value};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::{AssertSqlSafe, Executor, PgPool, Postgres, SqlSafeStr, SqlStr, Transaction};
use std::collections::HashMap;
use std::sync::Arc;

fn safe_sql(sql: String) -> SqlStr {
    AssertSqlSafe(Arc::<str>::from(sql)).into_sql_str()
}

#[derive(Debug)]
pub(super) struct CleanupGuard(pub(super) tokio::task::JoinHandle<()>);

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
pub(super) struct Queries {
    select_field: SqlStr,
    select_all: SqlStr,
    #[cfg(feature = "layered-store")]
    select_all_with_meta: SqlStr,
    upsert: SqlStr,
    exists_live: SqlStr,
    delete_expired_for_session: SqlStr,
    rename_live: SqlStr,
    remove_field: SqlStr,
    delete_session: SqlStr,
    expire_field: SqlStr,
    pub(super) cleanup_expired: SqlStr,
}

impl Queries {
    /// Builds all SQL statements for `table`.
    ///
    /// Callers must pass an identifier already validated by `validate_identifier`.
    pub(super) fn new(table: &str) -> Self {
        Self {
            select_field: safe_sql(format!(
                "select value from {table} where session_id = $1 and field = $2 and expires_at > now()"
            )),
            select_all: safe_sql(format!(
                "select field, value from {table} where session_id = $1 and expires_at > now()"
            )),
            #[cfg(feature = "layered-store")]
            select_all_with_meta: safe_sql(format!(
                r#"
                select field, value, hot_cache_ttl, extract(epoch from (expires_at - now()))::bigint as ttl
                from {table}
                where session_id = $1 and expires_at > now()
                "#
            )),
            upsert: safe_sql(format!(
                r#"
                insert into {table} (session_id, field, value, hot_cache_ttl, expires_at)
                values ($1, $2, $3, $4, now() + make_interval(secs => $5::double precision))
                on conflict (session_id, field) do update set
                    value = excluded.value,
                    expires_at = excluded.expires_at,
                    hot_cache_ttl = excluded.hot_cache_ttl
                "#
            )),
            exists_live: safe_sql(format!(
                "select exists(select 1 from {table} where session_id = $1 and expires_at > now())"
            )),
            delete_expired_for_session: safe_sql(format!(
                "delete from {table} where session_id = $1 and expires_at <= now()"
            )),
            rename_live: safe_sql(format!(
                "update {table} set session_id = $1 where session_id = $2 and expires_at > now()"
            )),
            remove_field: safe_sql(format!(
                "delete from {table} where session_id = $1 and field = $2 returning expires_at > now() as was_live"
            )),
            delete_session: safe_sql(format!(
                "delete from {table} where session_id = $1 returning expires_at > now() as was_live"
            )),
            expire_field: safe_sql(format!(
                r#"
                update {table}
                set expires_at = now() + make_interval(secs => $3::double precision)
                where session_id = $1 and field = $2 and expires_at > now()
                "#
            )),
            cleanup_expired: safe_sql(format!("delete from {table} where expires_at < now()")),
        }
    }
}

/// A Postgres-backed session store.
#[derive(Clone, Debug)]
pub struct PostgresStore {
    pool: PgPool,
    queries: Arc<Queries>,
    _cleanup: Arc<CleanupGuard>,
}

impl PostgresStore {
    async fn db_exists_live<'e, E>(&self, executor: E, session_id: &Id) -> Result<bool, Error>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let exists: bool = sqlx::query_scalar(self.queries.exists_live.clone())
            .bind(session_id.as_str())
            .fetch_one(executor)
            .await?;
        Ok(exists)
    }

    async fn db_rename_in_tx(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        old_session_id: &Id,
        new_session_id: &Id,
    ) -> Result<bool, Error> {
        if old_session_id == new_session_id {
            return self.db_exists_live(&mut **tx, old_session_id).await;
        }

        if self.db_exists_live(&mut **tx, new_session_id).await? {
            return Ok(false);
        }

        // Clear any unswept expired rows under new_session_id to avoid PK conflicts.
        sqlx::query(self.queries.delete_expired_for_session.clone())
            .bind(new_session_id.as_str())
            .execute(&mut **tx)
            .await?;

        let result = sqlx::query(self.queries.rename_live.clone())
            .bind(new_session_id.as_str())
            .bind(old_session_id.as_str())
            .execute(&mut **tx)
            .await?;

        Ok(result.rows_affected() > 0)
    }

    async fn db_remove<'e, E>(
        &self,
        executor: E,
        session_id: &Id,
        field: &str,
    ) -> Result<bool, Error>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let row: Option<(bool,)> = sqlx::query_as(self.queries.remove_field.clone())
            .bind(session_id.as_str())
            .bind(field)
            .fetch_optional(executor)
            .await?;

        Ok(matches!(row, Some((true,))))
    }

    async fn db_exec_upsert<'e, E>(
        &self,
        executor: E,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> Result<(), Error>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let hot_cache_ttl = hot_cache_ttl.map(|h| h.min(field_ttl));

        sqlx::query(self.queries.upsert.clone())
            .bind(session_id.as_str())
            .bind(field)
            .bind(value)
            .bind(hot_cache_ttl.map(i64::from))
            .bind(f64::from(field_ttl))
            .execute(executor)
            .await?;

        Ok(())
    }

    async fn db_upsert_raw(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
        old_session_id: Option<&Id>,
    ) -> Result<(), Error> {
        let Some(old_session_id) = old_session_id else {
            // Single statement is already atomic in Postgres; no transaction needed.
            if field_ttl.is_zero() {
                self.db_remove(&self.pool, session_id, field).await?;
            } else {
                self.db_exec_upsert(
                    &self.pool,
                    session_id,
                    field,
                    value,
                    field_ttl,
                    hot_cache_ttl,
                )
                .await?;
            }
            return Ok(());
        };

        let mut tx = self.pool.begin().await?;

        if old_session_id != session_id {
            if self.db_exists_live(&mut *tx, session_id).await? {
                return Err(Error::Backend(format!(
                    "rename failed: target session {session_id} already exists"
                )));
            }

            sqlx::query(self.queries.delete_expired_for_session.clone())
                .bind(session_id.as_str())
                .execute(&mut *tx)
                .await?;

            sqlx::query(self.queries.rename_live.clone())
                .bind(session_id.as_str())
                .bind(old_session_id.as_str())
                .execute(&mut *tx)
                .await?;
        }

        if field_ttl.is_zero() {
            self.db_remove(&mut *tx, session_id, field).await?;
        } else {
            self.db_exec_upsert(&mut *tx, session_id, field, value, field_ttl, hot_cache_ttl)
                .await?;
        }

        tx.commit().await?;

        Ok(())
    }
}

impl SessionStore for PostgresStore {
    type WriteTtl = Ttl;

    async fn get<T>(&self, session_id: &Id, field: &str) -> Result<Option<T>, Error>
    where
        T: Send + Sync + DeserializeOwned,
    {
        let result: Option<(Vec<u8>,)> = sqlx::query_as(self.queries.select_field.clone())
            .bind(session_id.as_str())
            .bind(field)
            .fetch_optional(&self.pool)
            .await?;

        match result {
            Some((data,)) => Ok(Some(deserialize_value(&data)?)),
            None => Ok(None),
        }
    }

    async fn get_all(&self, session_id: &Id) -> Result<Option<SessionMap>, Error> {
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(self.queries.select_all.clone())
            .bind(session_id.as_str())
            .fetch_all(&self.pool)
            .await?;

        if rows.is_empty() {
            return Ok(None);
        }

        let mut map = HashMap::with_capacity(rows.len());
        for (field, value) in rows {
            map.insert(field, value);
        }

        Ok(Some(SessionMap::new(map)))
    }

    async fn set<T>(
        &self,
        session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<Ttl> + Send,
    ) -> Result<(), Error>
    where
        T: Send + Sync + Serialize,
    {
        let field_ttl = field_ttl.into();
        let value_bytes = if field_ttl.is_zero() {
            Vec::new()
        } else {
            serialize_value(value)?
        };
        self.db_upsert_raw(session_id, field, &value_bytes, field_ttl, None, None)
            .await
    }

    async fn set_and_rename<T>(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<Ttl> + Send,
    ) -> Result<(), Error>
    where
        T: Send + Sync + Serialize,
    {
        let field_ttl = field_ttl.into();
        let value_bytes = if field_ttl.is_zero() {
            Vec::new()
        } else {
            serialize_value(value)?
        };
        self.db_upsert_raw(
            new_session_id,
            field,
            &value_bytes,
            field_ttl,
            None,
            Some(old_session_id),
        )
        .await
    }

    async fn rename_session_id(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
    ) -> Result<bool, Error> {
        if old_session_id == new_session_id {
            return self.db_exists_live(&self.pool, old_session_id).await;
        }

        let mut tx = self.pool.begin().await?;
        let result = self
            .db_rename_in_tx(&mut tx, old_session_id, new_session_id)
            .await?;
        tx.commit().await?;

        Ok(result)
    }

    async fn remove(&self, session_id: &Id, field: &str) -> Result<bool, Error> {
        self.db_remove(&self.pool, session_id, field).await
    }

    async fn delete(&self, session_id: &Id) -> Result<bool, Error> {
        let rows: Vec<(bool,)> = sqlx::query_as(self.queries.delete_session.clone())
            .bind(session_id.as_str())
            .fetch_all(&self.pool)
            .await?;

        Ok(rows.into_iter().any(|(was_live,)| was_live))
    }

    async fn expire_field(&self, session_id: &Id, field: &str, ttl: Ttl) -> Result<bool, Error> {
        if ttl.is_zero() {
            return self.remove(session_id, field).await;
        }

        let result = sqlx::query(self.queries.expire_field.clone())
            .bind(session_id.as_str())
            .bind(field)
            .bind(f64::from(ttl))
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

#[cfg(feature = "layered-store")]
impl crate::store::LayeredColdStore for PostgresStore {
    async fn get_all_with_meta(
        &self,
        session_id: &Id,
    ) -> Result<Option<(SessionMap, HashMap<String, Ttl>)>, Error> {
        let rows: Vec<(String, Vec<u8>, Option<i64>, i64)> =
            sqlx::query_as(self.queries.select_all_with_meta.clone())
                .bind(session_id.as_str())
                .fetch_all(&self.pool)
                .await?;

        if rows.is_empty() {
            return Ok(None);
        }

        let mut session_map = HashMap::with_capacity(rows.len());
        let mut meta_map = HashMap::with_capacity(rows.len());

        for (field, value, hot_cache_ttl, ttl) in rows {
            session_map.insert(field.clone(), value);
            meta_map.insert(field, clamp_hot_ttl(hot_cache_ttl, ttl)?);
        }

        Ok(Some((SessionMap::new(session_map), meta_map)))
    }

    async fn set_raw_with_meta(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> Result<(), Error> {
        self.db_upsert_raw(session_id, field, value, field_ttl, hot_cache_ttl, None)
            .await
    }

    async fn set_and_rename_raw_with_meta(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> Result<(), Error> {
        self.db_upsert_raw(
            new_session_id,
            field,
            value,
            field_ttl,
            hot_cache_ttl,
            Some(old_session_id),
        )
        .await
    }
}
