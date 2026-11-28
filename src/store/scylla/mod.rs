mod store_builder;
pub use store_builder::*;

use crate::Id;
use crate::session::MappingId;
#[cfg(feature = "layered-store")]
use crate::store::clamp_hot_ttl;
use crate::store::{Error, SessionMap, SessionStore, Ttl, deserialize_value, serialize_value};
use futures_util::stream::StreamExt;
use scylla::client::session::Session as ScyllaSession;
use scylla::statement::Consistency;
use scylla::statement::batch::{Batch, BatchType};
use scylla::statement::prepared::PreparedStatement;
use scylla::value::{CqlValue, Row};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::fmt::{self, Debug};
use std::sync::Arc;

const EXPIRE_FIELD_MAX_ATTEMPTS: u8 = 3;

fn backend_error<E: std::fmt::Display>(err: E) -> Error {
    Error::Backend(err.to_string())
}

/// Scylla rejects a TTL past 20 years rather than capping it.
const MAX_TTL_SECS: u64 = 630_720_000;

fn clamp_ttl(secs: u64) -> i32 {
    secs.min(MAX_TTL_SECS) as i32
}

/// The lifetime of the cookie this response sends when it has one, else
/// `fallback`. Never zero: CQL reads `using ttl 0` as "no expiry".
fn mapping_ttl(id: &Id, fallback: u64) -> i32 {
    clamp_ttl(id.issued_max_age().unwrap_or(fallback).max(1))
}

/// The lifetime to write `id`'s mapping row with after a write that keeps
/// something for `needed` seconds, or `None` to leave the row as it is.
///
/// `left` is what the row pointing at the write's mapping id has left: `None`
/// when there is no such row, `Some(None)` when it never expires.
///
/// A cookie this response sends lives exactly its `Max-Age`, so the row follows
/// it, up or down. Otherwise the client keeps the cookie it holds, whose lifetime
/// the server cannot know, and the row is only ever extended: far enough to
/// reach what was just written, never below what it has left. Shortening it
/// would strand every longer-lived field behind a cookie the client still
/// presents.
fn mapping_row_ttl(id: &Id, needed: u64, left: Option<Option<i32>>) -> Option<i32> {
    let ttl = mapping_ttl(id, needed);
    if id.issued_max_age().is_some() {
        return Some(ttl);
    }

    match left {
        Some(None) => None,
        Some(Some(left)) if left >= ttl => None,
        _ => Some(ttl),
    }
}

pub(super) struct ScyllaStoreInner {
    pub(super) session: Arc<ScyllaSession>,
    pub(super) select_mapping_id_stmt: PreparedStatement,
    pub(super) insert_mapping_id_stmt: PreparedStatement,
    pub(super) delete_mapping_id_stmt: PreparedStatement,
    pub(super) select_field_stmt: PreparedStatement,
    pub(super) select_field_exists_stmt: PreparedStatement,
    pub(super) select_all_stmt: PreparedStatement,
    #[cfg(feature = "layered-store")]
    pub(super) select_all_with_meta_stmt: PreparedStatement,
    pub(super) select_field_with_meta_stmt: PreparedStatement,
    pub(super) insert_with_ttl_stmt: PreparedStatement,
    pub(super) expire_field_stmt: PreparedStatement,
    pub(super) delete_field_stmt: PreparedStatement,
    pub(super) delete_partition_stmt: PreparedStatement,
}

/// A ScyllaDB-backed session store.
#[derive(Clone)]
pub struct ScyllaStore {
    inner: Arc<ScyllaStoreInner>,
}

impl Debug for ScyllaStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScyllaStore").finish_non_exhaustive()
    }
}

impl ScyllaStore {
    async fn get_mapping_id(&self, id: &Id) -> Result<Option<MappingId>, Error> {
        if let Some(mapping_id) = id.mapping_id() {
            return Ok(Some(mapping_id));
        }

        match self.db_get_mapping_id(id.as_str()).await? {
            Some((mapping_id, _)) => Ok(Some(id.set_mapping_id(mapping_id))),
            None => Ok(None),
        }
    }

    async fn get_or_create_mapping_id(&self, id: &Id) -> Result<MappingId, Error> {
        match self.get_mapping_id(id).await? {
            Some(mapping_id) => Ok(mapping_id),
            None => Ok(id.set_mapping_id(MappingId::random())),
        }
    }

    async fn resolve_mapping_id_for_write(
        &self,
        id: &Id,
        ttl: u64,
    ) -> Result<(MappingId, Option<i32>), Error> {
        if id.issued_max_age().is_some() {
            let mapping_id = self.get_or_create_mapping_id(id).await?;
            return Ok((mapping_id, mapping_row_ttl(id, ttl, None)));
        }

        let stored = self.db_get_mapping_id(id.as_str()).await?;
        let mapping_id = id.set_mapping_id(stored.map_or_else(MappingId::random, |(m, _)| m));
        let left = stored
            .filter(|(stored, _)| *stored == mapping_id)
            .map(|(_, left)| left);

        Ok((mapping_id, mapping_row_ttl(id, ttl, left)))
    }

    async fn db_get_mapping_id(
        &self,
        cookie_id: &str,
    ) -> Result<Option<(MappingId, Option<i32>)>, Error> {
        let row = self
            .inner
            .session
            .execute_unpaged(&self.inner.select_mapping_id_stmt, (cookie_id,))
            .await
            .map_err(backend_error)?
            .into_rows_result()
            .map_err(backend_error)?
            .maybe_first_row::<(String, Option<i32>)>()
            .map_err(backend_error)?;

        let Some((mapping_id, ttl)) = row else {
            return Ok(None);
        };

        mapping_id
            .parse::<MappingId>()
            .map(|mapping_id| Some((mapping_id, ttl)))
            .map_err(|err| Error::Backend(format!("stored mapping id is malformed: {err:?}")))
    }

    async fn db_insert_mapping_id(
        &self,
        id: &Id,
        internal: MappingId,
        ttl: i32,
    ) -> Result<(), Error> {
        self.inner
            .session
            .execute_unpaged(
                &self.inner.insert_mapping_id_stmt,
                (id.as_str(), internal.as_str(), ttl),
            )
            .await
            .map_err(backend_error)?;

        Ok(())
    }

    fn build_db_rename_id_batch(
        &self,
        old: &Id,
        new: &Id,
        mapping_id: MappingId,
        mapping_row_ttl: i32,
    ) -> (Batch, Vec<Vec<Option<CqlValue>>>) {
        let mut batch = Batch::new(BatchType::Logged);
        batch.set_consistency(Consistency::LocalQuorum);

        batch.append_statement(self.inner.insert_mapping_id_stmt.clone());
        batch.append_statement(self.inner.delete_mapping_id_stmt.clone());

        let values = vec![
            vec![
                Some(CqlValue::Text(new.as_str().to_string())),
                Some(CqlValue::Text(mapping_id.as_str().to_string())),
                Some(CqlValue::Int(mapping_row_ttl)),
            ],
            vec![Some(CqlValue::Text(old.as_str().to_string()))],
        ];

        (batch, values)
    }

    async fn db_write_raw(
        &self,
        id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> Result<(), Error> {
        if field_ttl.is_zero() {
            let Some(mapping_id) = self.get_mapping_id(id).await? else {
                return Ok(());
            };

            return self.db_delete_field(mapping_id.as_str(), field).await;
        }

        let (mapping_id, row_ttl) = self
            .resolve_mapping_id_for_write(id, field_ttl.into())
            .await?;

        if let Err(err) = tokio::try_join!(
            async {
                match row_ttl {
                    Some(row_ttl) => self.db_insert_mapping_id(id, mapping_id, row_ttl).await,
                    None => Ok(()),
                }
            },
            self.db_insert_field_value(mapping_id, field, value, field_ttl, hot_cache_ttl),
        ) {
            id.clear_mapping_id();
            return Err(err);
        }

        Ok(())
    }

    async fn db_rename_and_write_raw(
        &self,
        old: &Id,
        new: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> Result<(), Error> {
        let (existing, target_existing) = tokio::try_join!(
            self.db_get_mapping_id(old.as_str()),
            self.db_get_mapping_id(new.as_str())
        )?;

        if old != new && target_existing.is_some() {
            return Err(Error::Backend(format!(
                "rename failed: target session {new} already exists"
            )));
        }

        let Some((mapping_id, remaining_ttl)) = existing else {
            old.clear_mapping_id();
            return self
                .db_write_raw(new, field, value, field_ttl, hot_cache_ttl)
                .await;
        };

        if old == new {
            old.set_mapping_id(mapping_id);
            return self
                .db_write_raw(old, field, value, field_ttl, hot_cache_ttl)
                .await;
        }

        let carried = remaining_ttl.unwrap_or(0).max(i32::from(field_ttl)) as u64;
        let (mut batch, mut values) =
            self.build_db_rename_id_batch(old, new, mapping_id, mapping_ttl(new, carried));

        if field_ttl.is_zero() {
            batch.append_statement(self.inner.delete_field_stmt.clone());
            values.push(vec![
                Some(CqlValue::Text(mapping_id.as_str().to_string())),
                Some(CqlValue::Text(field.to_string())),
            ]);
        } else {
            batch.append_statement(self.inner.insert_with_ttl_stmt.clone());
            values.push(vec![
                Some(CqlValue::Text(mapping_id.as_str().to_string())),
                Some(CqlValue::Text(field.to_string())),
                Some(CqlValue::Blob(value.to_vec())),
                hot_cache_ttl.map(|hot| CqlValue::BigInt(i64::from(hot.min(field_ttl)))),
                Some(CqlValue::Int(clamp_ttl(field_ttl.into()))),
            ]);
        }

        self.inner
            .session
            .batch(&batch, values)
            .await
            .map_err(backend_error)?;

        new.set_mapping_id(mapping_id);
        old.clear_mapping_id();

        Ok(())
    }

    #[cfg(feature = "layered-store")]
    async fn db_select_all_fields_values_ttls(
        &self,
        internal: &str,
    ) -> Result<Vec<(String, Vec<u8>, Option<i64>, Option<i32>)>, Error> {
        let mut stream = self
            .inner
            .session
            .execute_iter(self.inner.select_all_with_meta_stmt.clone(), (internal,))
            .await
            .map_err(backend_error)?
            .rows_stream::<(String, Option<Vec<u8>>, Option<i64>, Option<i32>)>()
            .map_err(backend_error)?;

        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            let (field, value, hot_cache_ttl, ttl) = row.map_err(backend_error)?;
            if let Some(value) = value {
                rows.push((field, value, hot_cache_ttl, ttl));
            }
        }

        Ok(rows)
    }

    async fn db_field_exists(&self, mapping_id: &str, field: &str) -> Result<bool, Error> {
        let written_at = self
            .inner
            .session
            .execute_unpaged(&self.inner.select_field_exists_stmt, (mapping_id, field))
            .await
            .map_err(backend_error)?
            .into_rows_result()
            .map_err(backend_error)?
            .maybe_first_row::<(Option<i64>,)>()
            .map_err(backend_error)?;

        Ok(matches!(written_at, Some((Some(_),))))
    }

    async fn db_delete_field(&self, mapping_id: &str, field: &str) -> Result<(), Error> {
        self.inner
            .session
            .execute_unpaged(&self.inner.delete_field_stmt, (mapping_id, field))
            .await
            .map_err(backend_error)?;

        Ok(())
    }

    async fn db_select_field_value_ttl(
        &self,
        mapping_id: &str,
        field: &str,
    ) -> Result<Option<(Vec<u8>, Option<i64>)>, Error> {
        let row = self
            .inner
            .session
            .execute_unpaged(&self.inner.select_field_with_meta_stmt, (mapping_id, field))
            .await
            .map_err(backend_error)?
            .into_rows_result()
            .map_err(backend_error)?
            .maybe_first_row::<(Option<Vec<u8>>, Option<i64>)>()
            .map_err(backend_error)?;

        Ok(row.and_then(|(value, hot_cache_ttl)| value.map(|v| (v, hot_cache_ttl))))
    }

    async fn db_insert_field_value(
        &self,
        mapping_id: MappingId,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> Result<(), Error> {
        let hot_cache_ttl = hot_cache_ttl.map(|h| h.min(field_ttl));

        self.inner
            .session
            .execute_unpaged(
                &self.inner.insert_with_ttl_stmt,
                (
                    mapping_id.as_str(),
                    field,
                    value,
                    hot_cache_ttl.map(i64::from),
                    clamp_ttl(field_ttl.into()),
                ),
            )
            .await
            .map_err(backend_error)?;

        Ok(())
    }
}

impl SessionStore for ScyllaStore {
    type WriteTtl = Ttl;

    async fn get<T>(&self, session_id: &Id, field: &str) -> Result<Option<T>, Error>
    where
        T: Send + Sync + DeserializeOwned,
    {
        let Some(mapping_id) = self.get_mapping_id(session_id).await? else {
            return Ok(None);
        };

        let row = self
            .inner
            .session
            .execute_unpaged(&self.inner.select_field_stmt, (mapping_id.as_str(), field))
            .await
            .map_err(backend_error)?
            .into_rows_result()
            .map_err(backend_error)?
            .maybe_first_row::<(Option<Vec<u8>>,)>()
            .map_err(backend_error)?;

        match row {
            Some((Some(data),)) => Ok(Some(deserialize_value(&data)?)),
            _ => Ok(None),
        }
    }

    async fn get_all(&self, session_id: &Id) -> Result<Option<SessionMap>, Error> {
        let Some(mapping_id) = self.get_mapping_id(session_id).await? else {
            return Ok(None);
        };

        let mut stream = self
            .inner
            .session
            .execute_iter(self.inner.select_all_stmt.clone(), (mapping_id.as_str(),))
            .await
            .map_err(backend_error)?
            .rows_stream::<(String, Option<Vec<u8>>)>()
            .map_err(backend_error)?;

        let mut map = HashMap::new();
        while let Some(row) = stream.next().await {
            if let (field, Some(value)) = row.map_err(backend_error)? {
                map.insert(field, value);
            }
        }

        if map.is_empty() {
            return Ok(None);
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
        self.db_write_raw(session_id, field, &value_bytes, field_ttl, None)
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

        self.db_rename_and_write_raw(
            old_session_id,
            new_session_id,
            field,
            &value_bytes,
            field_ttl,
            None,
        )
        .await
    }

    async fn rename_session_id(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
    ) -> Result<bool, Error> {
        let Some((mapping_id, remaining)) = self.db_get_mapping_id(old_session_id.as_str()).await?
        else {
            old_session_id.clear_mapping_id();
            return Ok(false);
        };

        if old_session_id == new_session_id {
            return Ok(true);
        }

        if self
            .db_get_mapping_id(new_session_id.as_str())
            .await?
            .is_some()
        {
            return Ok(false);
        }

        let (batch, values) = self.build_db_rename_id_batch(
            old_session_id,
            new_session_id,
            mapping_id,
            mapping_ttl(new_session_id, remaining.unwrap_or(0).max(0) as u64),
        );

        self.inner
            .session
            .batch(&batch, values)
            .await
            .map_err(backend_error)?;

        new_session_id.set_mapping_id(mapping_id);
        old_session_id.clear_mapping_id();

        Ok(true)
    }

    async fn remove(&self, session_id: &Id, field: &str) -> Result<bool, Error> {
        let Some(mapping_id) = self.get_mapping_id(session_id).await? else {
            return Ok(false);
        };

        if !self.db_field_exists(mapping_id.as_str(), field).await? {
            return Ok(false);
        }

        self.db_delete_field(mapping_id.as_str(), field).await?;

        Ok(true)
    }

    async fn delete(&self, session_id: &Id) -> Result<bool, Error> {
        let Some((mapping_id, _)) = self.db_get_mapping_id(session_id.as_str()).await? else {
            session_id.clear_mapping_id();
            return Ok(false);
        };

        let mut batch = Batch::new(BatchType::Logged);
        batch.set_consistency(Consistency::LocalQuorum);
        batch.append_statement(self.inner.delete_mapping_id_stmt.clone());
        batch.append_statement(self.inner.delete_partition_stmt.clone());

        let values = vec![
            vec![Some(CqlValue::Text(session_id.as_str().to_string()))],
            vec![Some(CqlValue::Text(mapping_id.as_str().to_string()))],
        ];

        self.inner
            .session
            .batch(&batch, values)
            .await
            .map_err(backend_error)?;

        session_id.clear_mapping_id();

        Ok(true)
    }

    async fn expire_field(&self, session_id: &Id, field: &str, ttl: Ttl) -> Result<bool, Error> {
        let Some(mapping_id) = self.get_mapping_id(session_id).await? else {
            return Ok(false);
        };

        if ttl.is_zero() {
            return self.remove(session_id, field).await;
        }

        for _ in 0..EXPIRE_FIELD_MAX_ATTEMPTS {
            let Some((value, hot_cache_ttl)) = self
                .db_select_field_value_ttl(mapping_id.as_str(), field)
                .await?
            else {
                return Ok(false);
            };

            let qr = self
                .inner
                .session
                .execute_unpaged(
                    &self.inner.expire_field_stmt,
                    (
                        clamp_ttl(ttl.into()),
                        value.as_slice(),
                        hot_cache_ttl,
                        mapping_id.as_str(),
                        field,
                        value.as_slice(),
                    ),
                )
                .await
                .map_err(backend_error)?;

            let row = qr
                .into_rows_result()
                .map_err(backend_error)?
                .first_row::<Row>()
                .map_err(backend_error)?;
            let is_lwt_applied = matches!(row.columns.first(), Some(Some(CqlValue::Boolean(true))));

            if is_lwt_applied {
                let (mapping_id, row_ttl) = self
                    .resolve_mapping_id_for_write(session_id, ttl.into())
                    .await?;
                if let Some(row_ttl) = row_ttl {
                    self.db_insert_mapping_id(session_id, mapping_id, row_ttl)
                        .await?;
                }

                return Ok(true);
            }
        }

        Err(Error::Backend(format!(
            "expire_field gave up after {EXPIRE_FIELD_MAX_ATTEMPTS} attempts: field {field:?} \
             is being rewritten concurrently"
        )))
    }
}

#[cfg(feature = "layered-store")]
impl crate::store::LayeredColdStore for ScyllaStore {
    async fn get_all_with_meta(
        &self,
        session_id: &Id,
    ) -> Result<Option<(SessionMap, HashMap<String, Ttl>)>, Error> {
        let Some(mapping_id) = self.get_mapping_id(session_id).await? else {
            return Ok(None);
        };
        let rows = self
            .db_select_all_fields_values_ttls(mapping_id.as_str())
            .await?;

        if rows.is_empty() {
            return Ok(None);
        }

        let mut session_map = HashMap::with_capacity(rows.len());
        let mut meta_map = HashMap::with_capacity(rows.len());
        for (field, value, hot_cache_ttl, ttl) in rows {
            session_map.insert(field.clone(), value);

            // A row with no TTL never expires, so it never caps the hot TTL.
            let ttl = ttl.map_or(i64::from(i32::MAX), i64::from);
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
        self.db_write_raw(session_id, field, value, field_ttl, hot_cache_ttl)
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
        self.db_rename_and_write_raw(
            old_session_id,
            new_session_id,
            field,
            value,
            field_ttl,
            hot_cache_ttl,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mapping_row_gets_a_lifetime_the_clause_can_express() {
        let immediate = Id::default().with_issued_max_age(Some(0));
        assert_eq!(mapping_ttl(&immediate, 60), 1);

        let forever = Id::default().with_issued_max_age(Some(u64::MAX));
        assert_eq!(mapping_ttl(&forever, 60), MAX_TTL_SECS as i32);

        let ordinary = Id::default().with_issued_max_age(Some(600));
        assert_eq!(mapping_ttl(&ordinary, 60), 600);
    }

    #[test]
    fn a_write_on_a_held_cookie_never_shortens_the_row() {
        let held = Id::default();

        assert_eq!(mapping_row_ttl(&held, 300, Some(Some(7_776_000))), None);
        assert_eq!(mapping_row_ttl(&held, 300, Some(Some(300))), None);
        assert_eq!(mapping_row_ttl(&held, 300, Some(None)), None);
    }

    #[test]
    fn a_write_on_a_held_cookie_extends_the_row_to_reach_its_field() {
        let held = Id::default();

        assert_eq!(mapping_row_ttl(&held, 3600, Some(Some(60))), Some(3600));
        assert_eq!(mapping_row_ttl(&held, 3600, None), Some(3600));
        assert_eq!(mapping_row_ttl(&held, 0, None), Some(1));
    }

    #[test]
    fn a_sent_cookie_sets_the_row_to_its_lifetime() {
        let sent = Id::default().with_issued_max_age(Some(900));

        assert_eq!(
            mapping_row_ttl(&sent, 300, Some(Some(7_776_000))),
            Some(900)
        );
        assert_eq!(mapping_row_ttl(&sent, 3600, Some(Some(60))), Some(900));
        assert_eq!(mapping_row_ttl(&sent, 300, Some(None)), Some(900));
        assert_eq!(mapping_row_ttl(&sent, 300, None), Some(900));
    }

    #[test]
    fn a_session_cookie_borrows_the_fallback() {
        let session_cookie = Id::default();

        assert_eq!(mapping_ttl(&session_cookie, 60), 60);
        assert_eq!(mapping_ttl(&session_cookie, 0), 1);
        assert_eq!(mapping_ttl(&session_cookie, u64::MAX), MAX_TTL_SECS as i32);
    }

    #[test]
    fn a_field_ttl_is_held_to_what_scylla_accepts() {
        assert_eq!(clamp_ttl(60), 60);
        assert_eq!(clamp_ttl(0), 0);
        assert_eq!(clamp_ttl(i32::MAX as u64), MAX_TTL_SECS as i32);
    }
}
