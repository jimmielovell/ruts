use crate::Id;
use crate::session::ID_LEN;
use crate::store::{Error, SessionMap, SessionStore, Ttl, deserialize_value, serialize_value};
use moka::future::Cache;
use parking_lot::RwLock;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct StoredValue {
    data: Vec<u8>,
    expires_at: Instant,
}

type SessionKey = [u8; ID_LEN];
type FieldsMap = Arc<RwLock<HashMap<String, StoredValue>>>;

/// A highly concurrent, thread-safe in-memory session store backed by `moka`.
///
/// Ideal for production use cases where a local, fast cache is required,
/// or as a `HotStore` in a `LayeredStore` topology.
#[derive(Clone, Debug)]
pub struct MokaStore {
    data: Cache<SessionKey, FieldsMap>,
}

#[derive(Debug)]
pub struct MokaStoreBuilder {
    max_capacity: u64,
    time_to_live: Option<Duration>,
    time_to_idle: Option<Duration>,
}

impl Default for MokaStoreBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MokaStoreBuilder {
    pub fn new() -> Self {
        Self {
            max_capacity: 10_000,
            time_to_live: None,
            time_to_idle: None,
        }
    }

    /// Sets the maximum capacity of the cache.
    pub fn max_capacity(mut self, capacity: u64) -> Self {
        self.max_capacity = capacity;
        self
    }

    /// Sets the time to live for cache entries.
    pub fn time_to_live(mut self, ttl: Duration) -> Self {
        self.time_to_live = Some(ttl);
        self
    }

    /// Sets the time to idle for cache entries.
    pub fn time_to_idle(mut self, tti: Duration) -> Self {
        self.time_to_idle = Some(tti);
        self
    }

    pub fn build(self) -> MokaStore {
        let mut builder = Cache::builder().max_capacity(self.max_capacity);

        if let Some(ttl) = self.time_to_live {
            builder = builder.time_to_live(ttl);
        }
        if let Some(tti) = self.time_to_idle {
            builder = builder.time_to_idle(tti);
        }

        MokaStore {
            data: builder.build(),
        }
    }
}

impl MokaStore {
    pub fn builder() -> MokaStoreBuilder {
        MokaStoreBuilder::new()
    }

    async fn has_live_fields(&self, key: &SessionKey, now: Instant) -> bool {
        let Some(fields_lock) = self.data.get(key).await else {
            return false;
        };
        fields_lock.read().values().any(|v| v.expires_at > now)
    }

    async fn write_raw(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        if field_ttl.is_zero() {
            let _ = self.remove(session_id, field).await?;
            return Ok(());
        }

        let fields_lock = self
            .data
            .get_with(session_id.as_bytes(), async {
                Arc::new(RwLock::new(HashMap::new()))
            })
            .await;

        let mut fields = fields_lock.write();
        let now = Instant::now();

        fields.retain(|_, v| v.expires_at > now);
        fields.insert(
            field.to_string(),
            StoredValue {
                data: value.to_vec(),
                expires_at: now + Duration::from_secs(field_ttl.into()),
            },
        );

        Ok(())
    }

    async fn write_and_rename_raw(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        let old_key = old_session_id.as_bytes();
        let new_key = new_session_id.as_bytes();
        let now = Instant::now();

        if old_key != new_key && self.has_live_fields(&new_key, now).await {
            return Err(Error::Backend(format!(
                "rename failed: target session {new_session_id} already exists"
            )));
        }

        let fields_lock = match self.data.remove(&old_key).await {
            Some(lock) => lock,
            None if field_ttl.is_zero() => return Ok(()),
            None => Arc::new(RwLock::new(HashMap::new())),
        };

        let is_empty = {
            let mut fields = fields_lock.write();
            fields.retain(|_, v| v.expires_at > now);

            if field_ttl.is_zero() {
                fields.remove(field);
            } else {
                fields.insert(
                    field.to_string(),
                    StoredValue {
                        data: value.to_vec(),
                        expires_at: now + Duration::from_secs(field_ttl.into()),
                    },
                );
            }

            fields.is_empty()
        };

        if !is_empty {
            self.data.insert(new_key, fields_lock).await;
        }

        Ok(())
    }
}

impl SessionStore for MokaStore {
    type WriteTtl = Ttl;

    async fn get<T>(&self, session_id: &Id, field: &str) -> Result<Option<T>, Error>
    where
        T: Send + Sync + DeserializeOwned,
    {
        if let Some(fields_lock) = self.data.get(&session_id.as_bytes()).await {
            let fields = fields_lock.read();
            if let Some(value) = fields.get(field) {
                if value.expires_at > Instant::now() {
                    return Ok(Some(deserialize_value(&value.data)?));
                }
            }
        }

        Ok(None)
    }

    async fn get_all(&self, session_id: &Id) -> Result<Option<SessionMap>, Error> {
        let Some(fields_lock) = self.data.get(&session_id.as_bytes()).await else {
            return Ok(None);
        };

        let fields = fields_lock.read();
        if fields.is_empty() {
            return Ok(None);
        }

        let now = Instant::now();
        let mut map = HashMap::with_capacity(fields.len());

        for (k, v) in fields.iter() {
            if v.expires_at > now {
                map.insert(k.clone(), v.data.clone());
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
        if field_ttl.is_zero() {
            let _ = self.remove(session_id, field).await?;
            return Ok(());
        }

        let data_bytes = serialize_value(value)?;
        self.write_raw(session_id, field, &data_bytes, field_ttl)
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
        let data_bytes = if field_ttl.is_zero() {
            Vec::new()
        } else {
            serialize_value(value)?
        };
        self.write_and_rename_raw(
            old_session_id,
            new_session_id,
            field,
            &data_bytes,
            field_ttl,
        )
        .await
    }

    async fn rename_session_id(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
    ) -> Result<bool, Error> {
        let old_key = old_session_id.as_bytes();
        let new_key = new_session_id.as_bytes();
        let now = Instant::now();

        if old_key == new_key {
            return Ok(self.has_live_fields(&old_key, now).await);
        }

        if self.has_live_fields(&new_key, now).await {
            return Ok(false);
        }

        let Some(fields_lock) = self.data.remove(&old_key).await else {
            return Ok(false);
        };

        let is_empty = {
            let mut fields = fields_lock.write();
            fields.retain(|_, v| v.expires_at > now);
            fields.is_empty()
        };

        if is_empty {
            return Ok(false);
        }

        self.data.insert(new_key, fields_lock).await;

        Ok(true)
    }

    async fn remove(&self, session_id: &Id, field: &str) -> Result<bool, Error> {
        let key = session_id.as_bytes();
        let Some(fields_lock) = self.data.get(&key).await else {
            return Ok(false);
        };

        let (removed, is_empty) = {
            let mut fields = fields_lock.write();
            let now = Instant::now();
            fields.retain(|_, v| v.expires_at > now);
            let removed = fields.remove(field).is_some();
            (removed, fields.is_empty())
        };

        if is_empty {
            self.data.invalidate(&key).await;
        }

        Ok(removed)
    }

    async fn delete(&self, session_id: &Id) -> Result<bool, Error> {
        let Some(fields_lock) = self.data.remove(&session_id.as_bytes()).await else {
            return Ok(false);
        };

        let now = Instant::now();
        let had_live = fields_lock.read().values().any(|v| v.expires_at > now);

        Ok(had_live)
    }

    async fn expire_field(&self, session_id: &Id, field: &str, ttl: Ttl) -> Result<bool, Error> {
        let key = session_id.as_bytes();
        let Some(fields_lock) = self.data.get(&key).await else {
            return Ok(false);
        };

        let (updated, should_invalidate) = {
            let mut fields = fields_lock.write();
            let now = Instant::now();

            match fields.get_mut(field) {
                Some(value) if value.expires_at > now => {
                    if ttl.is_zero() {
                        fields.remove(field);
                        (true, fields.is_empty())
                    } else {
                        value.expires_at = now + Duration::from_secs(ttl.into());
                        (true, false)
                    }
                }
                _ => (false, false),
            }
        };

        if should_invalidate {
            self.data.invalidate(&key).await;
        }

        Ok(updated)
    }
}

#[cfg(feature = "layered-store")]
impl crate::store::LayeredHotStore for MokaStore {
    async fn set_raw(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        self.write_raw(session_id, field, value, field_ttl).await
    }

    async fn set_and_rename_raw(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        self.write_and_rename_raw(old_session_id, new_session_id, field, value, field_ttl)
            .await
    }

    async fn set_multiple(
        &self,
        session_id: &Id,
        pairs: &[(&str, &[u8], Ttl)],
    ) -> Result<(), Error> {
        let fields_lock = self
            .data
            .get_with(session_id.as_bytes(), async {
                Arc::new(RwLock::new(HashMap::new()))
            })
            .await;

        let mut fields = fields_lock.write();
        let now = Instant::now();

        fields.retain(|_, v| v.expires_at > now);

        for (field, data, field_ttl) in pairs {
            if field_ttl.is_zero() {
                continue;
            }

            fields.insert(
                field.to_string(),
                StoredValue {
                    data: data.to_vec(),
                    expires_at: now + Duration::from_secs((*field_ttl).into()),
                },
            );
        }

        Ok(())
    }
}
