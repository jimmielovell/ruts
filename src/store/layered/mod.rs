use crate::Id;
pub use crate::store::LayeredTtl;
use crate::store::{
    Error, LayeredColdStore, LayeredHotStore, SessionMap, SessionStore, Ttl, serialize_value,
};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;

/// Pairs each field with the hot-cache TTL the cold store reported for it.
///
/// A field missing from `hot_cache_ttl_map` is skipped rather than unwrapped:
/// the two maps are built together and should always agree, but a desync here
/// used to panic in the request path.
///
/// A field whose hot TTL is [`Ttl::ZERO`] is skipped too — that is the cold
/// store saying "never cache this", either because it was written that way or
/// because the field has less than a second left to live.
fn cacheable_pairs<'a>(
    session_map: &'a SessionMap,
    hot_cache_ttl_map: &HashMap<String, Ttl>,
) -> Vec<(&'a str, &'a [u8], Ttl)> {
    session_map
        .iter()
        .filter_map(|(field, value)| {
            let hot_cache_ttl = *hot_cache_ttl_map.get(field)?;
            if hot_cache_ttl.is_zero() {
                return None;
            }
            Some((field.as_str(), value.as_slice(), hot_cache_ttl))
        })
        .collect()
}

/// [`LayeredStore`], a composite store that layers a fast,
/// ephemeral "hot" cache (like Redis) on top of a slower, persistent "cold"
/// store (like Postgres or Scylla). It is designed for scenarios where sessions can have
/// long lifespans but should only occupy expensive cache when actively
/// being used, balancing performance and durability.
///
/// ## Example
///
/// ```rust,no_run
/// # #[cfg(all(feature = "layered-store", feature = "redis-store", feature = "postgres-store"))]
/// # mod docs {
/// # use ruts::Session;
/// # use ruts::store::redis::RedisStore;
/// # use ruts::store::postgres::PostgresStore;
/// # use ruts::store::layered::LayeredStore;
/// # use ruts::store::Ttl;
/// # type MySession = Session<LayeredStore<RedisStore, PostgresStore>>;
/// # #[derive(serde::Serialize)]
/// # struct User { id: i32 }
/// # async fn handler(session: MySession) {
/// # let user = User { id: 1 };
///
/// let long_term = Ttl::new(60 * 60 * 24 * 30).unwrap(); // 30 days
/// let short_term = Ttl::new(60 * 60).unwrap();          // 1 hour
///
/// // Write to both tiers with the same TTL.
/// session.set("prefs", &user, short_term).await.unwrap();
///
/// // Persist in cold for 30 days, but cap the hot cache at 1 hour.
/// session
///     .set("user", &user, long_term.with_hot_ttl(short_term))
///     .await
///     .unwrap();
///
/// // Cold only: persisted in cold, never cached in hot.
/// session
///     .set("idempotency-key", &user, long_term.cold_only())
///     .await
///     .unwrap();
///
/// // Hot only: stored in hot cache without touching the cold store.
/// session
///     .set("csrf", &"token", short_term.hot_only())
///     .await
///     .unwrap();
/// # }
/// # }
/// # fn main() {}
/// ```
#[derive(Clone, Debug)]
pub struct LayeredStore<Hot, Cold> {
    hot: Hot,
    cold: Cold,
}

impl<Hot, Cold> LayeredStore<Hot, Cold>
where
    Hot: SessionStore + LayeredHotStore,
    Cold: SessionStore + LayeredColdStore,
{
    /// Creates a new `LayeredStore`.
    ///
    /// # Arguments
    ///
    /// * `hot` - The fast cache store (e.g., `RedisStore` or `MokaStore`).
    /// * `cold` - The persistent source of truth (e.g., `PostgresStore` or `ScyllaStore`).
    pub fn new(hot: Hot, cold: Cold) -> Self {
        Self { hot, cold }
    }
}

impl<Hot, Cold> SessionStore for LayeredStore<Hot, Cold>
where
    Hot: SessionStore + LayeredHotStore,
    Cold: SessionStore + LayeredColdStore,
{
    type WriteTtl = LayeredTtl;

    async fn get<T>(&self, session_id: &Id, field: &str) -> Result<Option<T>, Error>
    where
        T: Send + Sync + DeserializeOwned,
    {
        match self.hot.get(session_id, field).await? {
            Some(value) => Ok(Some(value)),
            None => match self.cold.get_all_with_meta(session_id).await? {
                Some((session_map, hot_cache_ttl_map)) => {
                    let pairs_to_cache = cacheable_pairs(&session_map, &hot_cache_ttl_map);

                    if !pairs_to_cache.is_empty() {
                        self.hot.set_multiple(session_id, &pairs_to_cache).await?;
                    }

                    session_map.get(field)
                }
                None => Ok(None),
            },
        }
    }

    async fn get_all(&self, session_id: &Id) -> Result<Option<SessionMap>, Error> {
        let (hot_map, cold_result) = tokio::try_join!(
            self.hot.get_all(session_id),
            self.cold.get_all_with_meta(session_id),
        )?;

        let mut merged = match cold_result {
            Some((session_map, hot_cache_ttl_map)) => {
                let pairs_to_cache = cacheable_pairs(&session_map, &hot_cache_ttl_map);
                if !pairs_to_cache.is_empty() {
                    self.hot.set_multiple(session_id, &pairs_to_cache).await?;
                }
                session_map.into_inner()
            }
            None => HashMap::new(),
        };

        // Include any hot-only fields that do not exist in the cold store.
        if let Some(hot_map) = hot_map {
            for (field, value) in hot_map.into_inner() {
                merged.entry(field).or_insert(value);
            }
        }

        if merged.is_empty() {
            return Ok(None);
        }

        Ok(Some(SessionMap::new(merged)))
    }

    async fn set<T>(
        &self,
        session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<LayeredTtl> + Send,
    ) -> Result<(), Error>
    where
        T: Send + Sync + Serialize,
    {
        match field_ttl.into() {
            LayeredTtl::HotOnly(hot_ttl) => {
                if hot_ttl.is_zero() {
                    self.hot.remove(session_id, field).await?;
                } else {
                    let bytes = serialize_value(value)?;
                    self.hot.set_raw(session_id, field, &bytes, hot_ttl).await?;
                }

                Ok(())
            }
            LayeredTtl::ColdOnly(cold_ttl) => {
                let bytes = if cold_ttl.is_zero() {
                    Vec::new()
                } else {
                    serialize_value(value)?
                };
                self.cold
                    .set_raw_with_meta(session_id, field, &bytes, cold_ttl, Some(Ttl::ZERO))
                    .await
            }
            LayeredTtl::Both {
                field: cold_ttl,
                hot: hot_ttl,
            } => {
                let effective_hot_ttl = hot_ttl.min(cold_ttl);
                let bytes = if cold_ttl.is_zero() {
                    Vec::new()
                } else {
                    serialize_value(value)?
                };

                let hot_fut = async {
                    if effective_hot_ttl.is_zero() {
                        self.hot.remove(session_id, field).await.map(|_| ())
                    } else {
                        self.hot
                            .set_raw(session_id, field, &bytes, effective_hot_ttl)
                            .await
                    }
                };

                tokio::try_join!(
                    hot_fut,
                    self.cold.set_raw_with_meta(
                        session_id,
                        field,
                        &bytes,
                        cold_ttl,
                        Some(effective_hot_ttl),
                    ),
                )?;

                Ok(())
            }
        }
    }

    async fn set_and_rename<T>(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<LayeredTtl> + Send,
    ) -> Result<(), Error>
    where
        T: Send + Sync + Serialize,
    {
        match field_ttl.into() {
            LayeredTtl::HotOnly(hot_ttl) => {
                let bytes = if hot_ttl.is_zero() {
                    Vec::new()
                } else {
                    serialize_value(value)?
                };

                tokio::try_join!(
                    self.hot.set_and_rename_raw(
                        old_session_id,
                        new_session_id,
                        field,
                        &bytes,
                        hot_ttl,
                    ),
                    async {
                        self.cold
                            .rename_session_id(old_session_id, new_session_id)
                            .await
                            .map(|_| ())
                    },
                )?;

                Ok(())
            }
            LayeredTtl::ColdOnly(cold_ttl) => {
                let bytes = if cold_ttl.is_zero() {
                    Vec::new()
                } else {
                    serialize_value(value)?
                };

                tokio::try_join!(
                    async {
                        self.hot
                            .rename_session_id(old_session_id, new_session_id)
                            .await
                            .map(|_| ())
                    },
                    self.cold.set_and_rename_raw_with_meta(
                        old_session_id,
                        new_session_id,
                        field,
                        &bytes,
                        cold_ttl,
                        Some(Ttl::ZERO),
                    ),
                )?;

                Ok(())
            }
            LayeredTtl::Both {
                field: cold_ttl,
                hot: hot_ttl,
            } => {
                let effective_hot_ttl = hot_ttl.min(cold_ttl);
                let bytes = if cold_ttl.is_zero() {
                    Vec::new()
                } else {
                    serialize_value(value)?
                };
                tokio::try_join!(
                    self.hot.set_and_rename_raw(
                        old_session_id,
                        new_session_id,
                        field,
                        &bytes,
                        effective_hot_ttl,
                    ),
                    self.cold.set_and_rename_raw_with_meta(
                        old_session_id,
                        new_session_id,
                        field,
                        &bytes,
                        cold_ttl,
                        Some(effective_hot_ttl),
                    ),
                )?;
                Ok(())
            }
        }
    }

    async fn rename_session_id(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
    ) -> Result<bool, Error> {
        let (hot_result, cold_result) = tokio::try_join!(
            self.hot.rename_session_id(old_session_id, new_session_id),
            self.cold.rename_session_id(old_session_id, new_session_id),
        )?;

        Ok(hot_result || cold_result)
    }

    async fn remove(&self, session_id: &Id, field: &str) -> Result<bool, Error> {
        let (hot_removed, cold_removed) = tokio::try_join!(
            self.hot.remove(session_id, field),
            self.cold.remove(session_id, field),
        )?;

        Ok(hot_removed || cold_removed)
    }

    async fn delete(&self, session_id: &Id) -> Result<bool, Error> {
        let (hot_deleted, cold_deleted) =
            tokio::try_join!(self.hot.delete(session_id), self.cold.delete(session_id),)?;

        Ok(hot_deleted || cold_deleted)
    }

    async fn expire_field(&self, session_id: &Id, field: &str, ttl: Ttl) -> Result<bool, Error> {
        if ttl.is_zero() {
            let (hot_removed, cold_removed) = tokio::try_join!(
                self.hot.remove(session_id, field),
                self.cold.expire_field(session_id, field, ttl),
            )?;
            return Ok(hot_removed || cold_removed);
        }

        if self.cold.expire_field(session_id, field, ttl).await? {
            self.hot.remove(session_id, field).await?;
            return Ok(true);
        }

        self.hot.expire_field(session_id, field, ttl).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cacheable_pairs_skips_fields_missing_from_meta() {
        let mut fields = HashMap::new();
        fields.insert("present".to_string(), vec![1u8, 2, 3]);
        fields.insert("absent_from_meta".to_string(), vec![4u8, 5]);
        let session_map = SessionMap::new(fields);

        let mut meta = HashMap::new();
        meta.insert("present".to_string(), Ttl::new(30).unwrap());

        let pairs = cacheable_pairs(&session_map, &meta);

        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0, "present");
        assert_eq!(pairs[0].1, &[1u8, 2, 3]);
        assert_eq!(pairs[0].2, Ttl::new(30).unwrap());
    }

    #[test]
    fn cacheable_pairs_skips_fields_the_cold_store_will_not_cache() {
        let mut fields = HashMap::new();
        fields.insert("cache_me".to_string(), vec![1u8]);
        fields.insert("never_cache".to_string(), vec![2u8]);
        let session_map = SessionMap::new(fields);

        let mut meta = HashMap::new();
        meta.insert("cache_me".to_string(), Ttl::new(30).unwrap());
        meta.insert("never_cache".to_string(), Ttl::ZERO);

        let pairs = cacheable_pairs(&session_map, &meta);

        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0, "cache_me");
    }

    #[cfg(feature = "moka-store")]
    mod layered_behavior {
        use super::*;
        use crate::store::moka::MokaStoreBuilder;
        use parking_lot::Mutex;
        use std::sync::Arc;

        struct ColdEntry {
            bytes: Vec<u8>,
            field_ttl: Ttl,
            hot_ttl: Ttl,
        }

        type ColdData = HashMap<String, HashMap<String, ColdEntry>>;

        #[derive(Clone, Default)]
        struct InMemoryCold {
            data: Arc<Mutex<ColdData>>,
        }

        impl SessionStore for InMemoryCold {
            type WriteTtl = Ttl;

            async fn get<T: Send + Sync + DeserializeOwned>(
                &self,
                session_id: &Id,
                field: &str,
            ) -> Result<Option<T>, Error> {
                let guard = self.data.lock();
                let Some(entry) = guard
                    .get(session_id.as_str())
                    .and_then(|fields| fields.get(field))
                else {
                    return Ok(None);
                };
                crate::store::deserialize_value(&entry.bytes).map(Some)
            }

            async fn get_all(&self, session_id: &Id) -> Result<Option<SessionMap>, Error> {
                let guard = self.data.lock();
                let Some(fields) = guard.get(session_id.as_str()) else {
                    return Ok(None);
                };
                if fields.is_empty() {
                    return Ok(None);
                }
                let map = fields
                    .iter()
                    .map(|(k, entry)| (k.clone(), entry.bytes.clone()))
                    .collect();
                Ok(Some(SessionMap::new(map)))
            }

            async fn set<T: Send + Sync + Serialize>(
                &self,
                session_id: &Id,
                field: &str,
                value: &T,
                field_ttl: impl Into<Ttl> + Send,
            ) -> Result<(), Error> {
                let field_ttl = field_ttl.into();
                let bytes = if field_ttl.is_zero() {
                    Vec::new()
                } else {
                    serialize_value(value)?
                };
                self.set_raw_with_meta(session_id, field, &bytes, field_ttl, None)
                    .await
            }

            async fn set_and_rename<T: Send + Sync + Serialize>(
                &self,
                old_session_id: &Id,
                new_session_id: &Id,
                field: &str,
                value: &T,
                field_ttl: impl Into<Ttl> + Send,
            ) -> Result<(), Error> {
                let field_ttl = field_ttl.into();
                let bytes = if field_ttl.is_zero() {
                    Vec::new()
                } else {
                    serialize_value(value)?
                };
                self.set_and_rename_raw_with_meta(
                    old_session_id,
                    new_session_id,
                    field,
                    &bytes,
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
                let mut guard = self.data.lock();
                if old_session_id == new_session_id {
                    return Ok(guard.contains_key(old_session_id.as_str()));
                }
                if guard.contains_key(new_session_id.as_str()) {
                    return Ok(false);
                }
                let Some(fields) = guard.remove(old_session_id.as_str()) else {
                    return Ok(false);
                };
                guard.insert(new_session_id.to_string(), fields);
                Ok(true)
            }

            async fn remove(&self, session_id: &Id, field: &str) -> Result<bool, Error> {
                let mut guard = self.data.lock();
                let Some(fields) = guard.get_mut(session_id.as_str()) else {
                    return Ok(false);
                };
                let removed = fields.remove(field).is_some();
                if fields.is_empty() {
                    guard.remove(session_id.as_str());
                }
                Ok(removed)
            }

            async fn delete(&self, session_id: &Id) -> Result<bool, Error> {
                Ok(self.data.lock().remove(session_id.as_str()).is_some())
            }

            async fn expire_field(
                &self,
                session_id: &Id,
                field: &str,
                ttl: Ttl,
            ) -> Result<bool, Error> {
                if ttl.is_zero() {
                    return self.remove(session_id, field).await;
                }
                let mut guard = self.data.lock();
                let Some(entry) = guard
                    .get_mut(session_id.as_str())
                    .and_then(|fields| fields.get_mut(field))
                else {
                    return Ok(false);
                };
                entry.field_ttl = ttl;
                Ok(true)
            }
        }

        impl LayeredColdStore for InMemoryCold {
            async fn get_all_with_meta(
                &self,
                session_id: &Id,
            ) -> Result<Option<(SessionMap, HashMap<String, Ttl>)>, Error> {
                let guard = self.data.lock();
                let Some(fields) = guard.get(session_id.as_str()) else {
                    return Ok(None);
                };
                if fields.is_empty() {
                    return Ok(None);
                }
                let mut data = HashMap::with_capacity(fields.len());
                let mut meta = HashMap::with_capacity(fields.len());
                for (k, entry) in fields {
                    data.insert(k.clone(), entry.bytes.clone());
                    meta.insert(k.clone(), entry.hot_ttl.min(entry.field_ttl));
                }
                Ok(Some((SessionMap::new(data), meta)))
            }

            async fn set_raw_with_meta(
                &self,
                session_id: &Id,
                field: &str,
                value: &[u8],
                field_ttl: Ttl,
                hot_cache_ttl: Option<Ttl>,
            ) -> Result<(), Error> {
                if field_ttl.is_zero() {
                    let _ = self.remove(session_id, field).await?;
                    return Ok(());
                }
                let hot_ttl = hot_cache_ttl.map_or(field_ttl, |h| h.min(field_ttl));
                self.data
                    .lock()
                    .entry(session_id.to_string())
                    .or_default()
                    .insert(
                        field.to_string(),
                        ColdEntry {
                            bytes: value.to_vec(),
                            field_ttl,
                            hot_ttl,
                        },
                    );
                Ok(())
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
                {
                    let mut guard = self.data.lock();
                    if old_session_id != new_session_id
                        && guard.contains_key(new_session_id.as_str())
                    {
                        return Err(Error::Backend("target session already exists".into()));
                    }
                    if old_session_id != new_session_id {
                        if let Some(fields) = guard.remove(old_session_id.as_str()) {
                            guard.insert(new_session_id.to_string(), fields);
                        }
                    }
                }
                self.set_raw_with_meta(new_session_id, field, value, field_ttl, hot_cache_ttl)
                    .await
            }
        }

        #[tokio::test]
        async fn zero_field_ttl_with_nonzero_hot_ttl_clears_hot_tier() {
            let hot = MokaStoreBuilder::new().build();
            let cold = InMemoryCold::default();
            let store = LayeredStore::new(hot.clone(), cold);
            let id = Id::new();

            store
                .set(&id, "k", &42i64, Ttl::new(60).unwrap())
                .await
                .unwrap();
            assert_eq!(hot.get::<i64>(&id, "k").await.unwrap(), Some(42));

            store
                .set(
                    &id,
                    "k",
                    &99i64,
                    Ttl::ZERO.with_hot_ttl(Ttl::new(30).unwrap()),
                )
                .await
                .unwrap();

            assert!(hot.get::<i64>(&id, "k").await.unwrap().is_none());
            assert!(store.get::<i64>(&id, "k").await.unwrap().is_none());
        }

        #[tokio::test]
        async fn rename_succeeds_when_session_has_cooled_out_of_hot_tier() {
            let hot = MokaStoreBuilder::new().build();
            let cold = InMemoryCold::default();
            let store = LayeredStore::new(hot.clone(), cold);
            let old = Id::new();
            let new = old.successor();

            store
                .set(&old, "user", &7i64, Ttl::new(60).unwrap().cold_only())
                .await
                .unwrap();
            assert!(hot.get::<i64>(&old, "user").await.unwrap().is_none());

            assert!(
                store.rename_session_id(&old, &new).await.unwrap(),
                "rename must succeed even when the session is absent from the hot cache"
            );
            assert_eq!(store.get::<i64>(&new, "user").await.unwrap(), Some(7));
            assert!(store.get::<i64>(&old, "user").await.unwrap().is_none());
        }

        #[tokio::test]
        async fn expire_field_invalidates_hot_copy_and_respects_cold_metadata() {
            let hot = MokaStoreBuilder::new().build();
            let cold = InMemoryCold::default();
            let store = LayeredStore::new(hot.clone(), cold);
            let id = Id::new();

            store
                .set(&id, "never_hot", &1i64, Ttl::new(60).unwrap().cold_only())
                .await
                .unwrap();

            assert!(
                store
                    .expire_field(&id, "never_hot", Ttl::new(120).unwrap())
                    .await
                    .unwrap()
            );
            assert!(
                hot.get::<i64>(&id, "never_hot").await.unwrap().is_none(),
                "expire_field must not populate or extend a never-cached field in hot tier"
            );
        }

        #[tokio::test]
        async fn hot_only_stays_out_of_cold_and_supports_all_session_ops() {
            let hot = MokaStoreBuilder::new().build();
            let cold = InMemoryCold::default();
            let store = LayeredStore::new(hot.clone(), cold.clone());
            let id = Id::new();
            let ttl = Ttl::new(60).unwrap();

            store
                .set(&id, "csrf", &"tok-1", ttl.hot_only())
                .await
                .unwrap();

            // Stored in hot, never touches cold.
            assert_eq!(
                hot.get::<String>(&id, "csrf").await.unwrap(),
                Some("tok-1".to_string())
            );
            assert!(cold.get::<String>(&id, "csrf").await.unwrap().is_none());
            assert_eq!(
                store.get::<String>(&id, "csrf").await.unwrap(),
                Some("tok-1".to_string())
            );

            // get_all includes hot-only fields alongside cold fields.
            store
                .set(&id, "user", &42i64, ttl.cold_only())
                .await
                .unwrap();
            let all = store.get_all(&id).await.unwrap().unwrap();
            assert_eq!(all.len(), 2);
            assert_eq!(
                all.get::<String>("csrf").unwrap(),
                Some("tok-1".to_string())
            );
            assert_eq!(all.get::<i64>("user").unwrap(), Some(42));

            // expire_field works on hot-only fields without deleting them or writing to cold.
            assert!(
                store
                    .expire_field(&id, "csrf", Ttl::new(120).unwrap())
                    .await
                    .unwrap()
            );
            assert_eq!(
                store.get::<String>(&id, "csrf").await.unwrap(),
                Some("tok-1".to_string())
            );
            assert!(cold.get::<String>(&id, "csrf").await.unwrap().is_none());

            // set_and_rename rotates both tiers while keeping the hot-only field out of cold.
            let next = id.successor();
            store
                .set_and_rename(&id, &next, "flash", &"hello", ttl.hot_only())
                .await
                .unwrap();
            assert_eq!(store.get::<i64>(&next, "user").await.unwrap(), Some(42));
            assert_eq!(
                store.get::<String>(&next, "csrf").await.unwrap(),
                Some("tok-1".to_string())
            );
            assert_eq!(
                store.get::<String>(&next, "flash").await.unwrap(),
                Some("hello".to_string())
            );
            assert!(cold.get::<String>(&next, "flash").await.unwrap().is_none());
            assert!(store.get_all(&id).await.unwrap().is_none());

            // remove reports true for hot-only fields.
            assert!(store.remove(&next, "csrf").await.unwrap());
            assert!(!store.remove(&next, "csrf").await.unwrap());
            assert!(store.get::<String>(&next, "csrf").await.unwrap().is_none());
        }

        #[tokio::test]
        async fn hot_only_session_can_be_renamed_and_deleted_without_cold_rows() {
            let hot = MokaStoreBuilder::new().build();
            let cold = InMemoryCold::default();
            let store = LayeredStore::new(hot.clone(), cold.clone());
            let old = Id::new();
            let new = old.successor();

            store
                .set(&old, "ephemeral", &1i64, Ttl::new(60).unwrap().hot_only())
                .await
                .unwrap();
            assert!(cold.get_all(&old).await.unwrap().is_none());

            assert!(store.rename_session_id(&old, &new).await.unwrap());
            assert_eq!(store.get::<i64>(&new, "ephemeral").await.unwrap(), Some(1));
            assert!(store.get::<i64>(&old, "ephemeral").await.unwrap().is_none());

            assert!(store.delete(&new).await.unwrap());
            assert!(!store.delete(&new).await.unwrap());
        }
    }
}
