use crate::Id;
use crate::store::{Error, SessionMap, Ttl, serialize_value};
use serde::Serialize;
use std::collections::HashMap;
use std::future::Future;

/// Internal API allowing [`LayeredStore`](crate::store::layered::LayeredStore)
/// to write pre-serialized values to a hot tier without double serialization,
/// and to warm multiple `(field, value, cache_ttl)` triplets in a single round-trip.
pub trait LayeredHotStore: Clone + Send + Sync + 'static {
    /// Stores pre-serialized bytes for `field` under `session_id` with `field_ttl`.
    fn set_raw(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Stores pre-serialized bytes for `field` and renames `old_session_id` to `new_session_id`.
    fn set_and_rename_raw(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Caches each triplet under `session_id`.
    ///
    /// A pair whose TTL is [`Ttl::ZERO`] is skipped rather than cached: that is
    /// the cold store marking a field as one the hot tier should not hold.
    /// `LayeredStore` filters those out before calling, so skipping here only
    /// catches a stray — cheaper than failing a session read over it.
    fn set_multiple(
        &self,
        session_id: &Id,
        pairs: &[(&str, &[u8], Ttl)],
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Hot-cache TTL metadata keyed by field name.
pub type HotCacheTtlMap = HashMap<String, Ttl>;

/// Internal API allowing [`LayeredStore`](crate::store::layered::LayeredStore)
/// to save and retrieve caching metadata alongside session data without
/// polluting the public [`SessionStore`](crate::store::SessionStore) trait.
pub trait LayeredColdStore: Clone + Send + Sync + 'static {
    /// Retrieves all session fields and their corresponding hot_cache_ttl.
    ///
    /// The two maps must carry the same keys: every field returned needs an
    /// entry, and a field the hot tier should not hold is reported with
    /// [`Ttl::ZERO`] rather than left out.
    fn get_all_with_meta(
        &self,
        session_id: &Id,
    ) -> impl Future<Output = Result<Option<(SessionMap, HotCacheTtlMap)>, Error>> + Send;

    /// Updates a session field with pre-serialized bytes along with its caching metadata.
    fn set_raw_with_meta(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Updates a session field with pre-serialized bytes and rename along with its caching metadata.
    fn set_and_rename_raw_with_meta(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Updates a session field along with its specific caching metadata.
    fn set_with_meta<T: Serialize + Send + Sync>(
        &self,
        session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async move {
            let bytes = if field_ttl.is_zero() {
                Vec::new()
            } else {
                serialize_value(value)?
            };
            self.set_raw_with_meta(session_id, field, &bytes, field_ttl, hot_cache_ttl)
                .await
        }
    }

    /// Inserts a session field with rename along with its specific caching metadata.
    fn set_and_rename_with_meta<T: Serialize + Send + Sync>(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: Ttl,
        hot_cache_ttl: Option<Ttl>,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async move {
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
                hot_cache_ttl,
            )
            .await
        }
    }
}
