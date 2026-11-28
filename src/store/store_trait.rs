use crate::Id;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Encoding failed with: {0}")]
    Encode(String),
    #[error("Decoding failed with: {0}")]
    Decode(String),
    #[error("{0}")]
    Backend(String),
}

#[cfg(feature = "redis-store")]
impl From<fred::error::Error> for Error {
    fn from(value: fred::error::Error) -> Self {
        Error::Backend(value.to_string())
    }
}

#[cfg(feature = "postgres-store")]
impl From<sqlx::Error> for Error {
    fn from(value: sqlx::Error) -> Self {
        Error::Backend(value.to_string())
    }
}

#[cfg(feature = "bincode")]
impl From<bincode::error::EncodeError> for Error {
    fn from(value: bincode::error::EncodeError) -> Self {
        Error::Encode(value.to_string())
    }
}

#[cfg(feature = "bincode")]
impl From<bincode::error::DecodeError> for Error {
    fn from(value: bincode::error::DecodeError) -> Self {
        Error::Decode(value.to_string())
    }
}

#[cfg(not(any(feature = "bincode", feature = "messagepack")))]
compile_error!(
    "ruts needs a serialization backend: enable either the `bincode` (default) or \
     `messagepack` feature"
);

#[cfg(feature = "messagepack")]
pub fn serialize_value<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    rmp_serde::to_vec(value).map_err(|e| Error::Encode(e.to_string()))
}

#[cfg(feature = "messagepack")]
pub(crate) fn deserialize_value<T: DeserializeOwned>(value: &[u8]) -> Result<T, Error> {
    rmp_serde::from_slice(value).map_err(|e| Error::Decode(e.to_string()))
}

#[cfg(all(feature = "bincode", not(feature = "messagepack")))]
pub fn serialize_value<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    let e = bincode::serde::encode_to_vec(value, bincode::config::standard())?;
    Ok(e)
}

#[cfg(all(feature = "bincode", not(feature = "messagepack")))]
pub(crate) fn deserialize_value<T: DeserializeOwned>(value: &[u8]) -> Result<T, Error> {
    let (d, _) = bincode::serde::decode_from_slice(value, bincode::config::standard())?;
    Ok(d)
}

/// Validates a SQL/CQL identifier (table, schema, or keyspace name).
#[cfg(any(feature = "postgres-store", feature = "scylla-store"))]
pub(crate) fn validate_identifier(name: &str, max_len: usize) -> Result<(), Error> {
    let bytes = name.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return Err(Error::Backend(format!(
            "invalid identifier {name:?}: must be 1-{max_len} bytes"
        )));
    };
    if bytes.len() > max_len {
        return Err(Error::Backend(format!(
            "invalid identifier {name:?}: must be 1-{max_len} bytes"
        )));
    }
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return Err(Error::Backend(format!(
            "invalid identifier {name:?}: must start with a letter or underscore"
        )));
    }
    if !rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
        return Err(Error::Backend(format!(
            "invalid identifier {name:?}: only ASCII alphanumerics and underscore allowed"
        )));
    }

    Ok(())
}

/// Clamps an optional stored hot-cache TTL against a field's remaining TTL.
#[cfg(all(
    feature = "layered-store",
    any(feature = "postgres-store", feature = "scylla-store")
))]
pub(crate) fn clamp_hot_ttl(hot_cache_ttl: Option<i64>, remaining_ttl: i64) -> Result<Ttl, Error> {
    let hot_ttl = hot_cache_ttl
        .filter(|t| *t >= 0)
        .unwrap_or(remaining_ttl)
        .min(remaining_ttl)
        .max(0);
    Ttl::new(hot_ttl)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ttl(i32);

impl Ttl {
    /// Instructs the store to not store this value.
    ///
    /// Writing a field with this TTL removes it from the store if it already
    /// existed and defers persisting it.
    pub const ZERO: Ttl = Ttl(0);

    pub fn new(secs: i64) -> Result<Self, Error> {
        if secs < 0 || secs > i32::MAX as i64 {
            return Err(Error::Backend(format!(
                "invalid ttl {secs}: must be 0..={}",
                i32::MAX
            )));
        }

        Ok(Ttl(secs as i32))
    }

    /// The validated TTL in seconds (always `0..=i32::MAX`).
    pub const fn get(self) -> i32 {
        self.0
    }

    /// Whether this TTL is [`Ttl::ZERO`].
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Pairs this field TTL with a shorter hot-cache TTL for
    /// [`LayeredStore`](crate::store::layered::LayeredStore).
    ///
    /// The hot TTL is capped at `self`. Passing [`Ttl::ZERO`] is equivalent to
    /// [`Ttl::cold_only`].
    #[cfg(feature = "layered-store")]
    pub fn with_hot_ttl(self, hot_ttl: Ttl) -> LayeredTtl {
        if hot_ttl.is_zero() {
            LayeredTtl::ColdOnly(self)
        } else {
            LayeredTtl::Both {
                field: self,
                hot: hot_ttl.min(self),
            }
        }
    }

    /// Stores the field only in the cold tier of a
    /// [`LayeredStore`](crate::store::layered::LayeredStore) without touching
    /// the hot store on writes, and marks it never to be cached on reads.
    #[cfg(feature = "layered-store")]
    pub const fn cold_only(self) -> LayeredTtl {
        LayeredTtl::ColdOnly(self)
    }

    /// Stores the field only in the hot tier of a
    /// [`LayeredStore`](crate::store::layered::LayeredStore) without touching
    /// the cold store.
    #[cfg(feature = "layered-store")]
    pub const fn hot_only(self) -> LayeredTtl {
        LayeredTtl::HotOnly(self)
    }
}

/// Write placement and TTL policy for [`LayeredStore`](crate::store::layered::LayeredStore).
///
/// Construct via `From<Ttl>` (writes to both tiers with the same TTL) or the
/// helper methods on [`Ttl`]: [`Ttl::with_hot_ttl`], [`Ttl::cold_only`], and
/// [`Ttl::hot_only`].
#[cfg(feature = "layered-store")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayeredTtl {
    /// Store in both tiers: `field` TTL in cold, `hot` TTL (capped at `field`) in hot.
    Both { field: Ttl, hot: Ttl },
    /// Store in cold tier only; skip the hot tier on writes and never warm on reads.
    ColdOnly(Ttl),
    /// Store in hot tier only; skip the cold tier completely on writes.
    HotOnly(Ttl),
}

#[cfg(feature = "layered-store")]
impl From<Ttl> for LayeredTtl {
    fn from(ttl: Ttl) -> Self {
        Self::Both {
            field: ttl,
            hot: ttl,
        }
    }
}

impl From<Ttl> for i32 {
    fn from(ttl: Ttl) -> i32 {
        ttl.0
    }
}

impl From<Ttl> for u64 {
    fn from(t: Ttl) -> u64 {
        t.0 as u64
    }
}

impl From<Ttl> for i64 {
    fn from(t: Ttl) -> i64 {
        t.0 as i64
    }
}

impl From<Ttl> for f64 {
    fn from(t: Ttl) -> f64 {
        t.0 as f64
    }
}

#[derive(Debug, Clone)]
pub struct SessionMap(HashMap<String, Vec<u8>>);

impl SessionMap {
    #[cfg(any(
        feature = "redis-store",
        feature = "postgres-store",
        feature = "moka-store",
        feature = "scylla-store",
        feature = "layered-store",
    ))]
    pub(crate) fn new(map: HashMap<String, Vec<u8>>) -> Self {
        Self(map)
    }

    pub fn get<T: DeserializeOwned>(&self, field: &str) -> Result<Option<T>, Error> {
        match self.0.get(field) {
            Some(bytes) => deserialize_value(bytes).map(Some),
            None => Ok(None),
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(feature = "layered-store")]
    pub(crate) fn iter(&self) -> std::collections::hash_map::Iter<'_, String, Vec<u8>> {
        self.0.iter()
    }

    #[cfg(feature = "layered-store")]
    pub(crate) fn into_inner(self) -> HashMap<String, Vec<u8>> {
        self.0
    }
}

pub trait SessionStore: Clone + Send + Sync + 'static {
    /// TTL specification accepted by [`set`](Self::set) and
    /// [`set_and_rename`](Self::set_and_rename).
    ///
    /// Single-tier stores use [`Ttl`]; [`LayeredStore`](crate::store::layered::LayeredStore)
    /// uses [`LayeredTtl`], which accepts plain [`Ttl`] as well as
    /// [`Ttl::with_hot_ttl`], [`Ttl::cold_only`], and [`Ttl::hot_only`].
    type WriteTtl: From<Ttl> + Send;

    /// Gets the `value` for a `field` stored at `session_id`.
    fn get<T>(
        &self,
        session_id: &Id,
        field: &str,
    ) -> impl Future<Output = Result<Option<T>, Error>> + Send
    where
        T: Send + Sync + DeserializeOwned;

    /// Gets all the `field`-`value` pairs stored at `session_id`.
    fn get_all(
        &self,
        session_id: &Id,
    ) -> impl Future<Output = Result<Option<SessionMap>, Error>> + Send;

    /// Sets a `field` stored at `session_id` to the new `value` using a field-specific TTL.
    ///
    /// A `field_ttl` of [`Ttl::ZERO`] means the value must not be stored: the
    /// field is removed if it exists, the new value is never written, and no
    /// session is established for it.
    fn set<T>(
        &self,
        session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<Self::WriteTtl> + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send
    where
        T: Send + Sync + Serialize;

    /// Updates a `field` stored at `session_id` to the new `value` and renames
    /// the session ID from `old_session_id` to `new_session_id`.
    ///
    /// Returns an error if `old_session_id != new_session_id` and `new_session_id`
    /// already exists (session-fixation guard).
    ///
    /// A `field_ttl` of [`Ttl::ZERO`] still renames the session, but drops the
    /// field from it rather than storing the value.
    fn set_and_rename<T>(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<Self::WriteTtl> + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send
    where
        T: Send + Sync + Serialize;

    /// Renames `old_session_id` to `new_session_id` if `old_session_id` exists.
    /// Acts as session-fixation protection.
    fn rename_session_id(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
    ) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Removes the `field` along with its `value` stored at `session_id`.
    /// When the last field is removed, the session is functionally deleted.
    fn remove(
        &self,
        session_id: &Id,
        field: &str,
    ) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Deletes all `field`s along with their `value`s stored in `session_id`.
    fn delete(&self, session_id: &Id) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Extends the TTL of a specific `field` belonging to `session_id`.
    /// Returns `true` if the field existed and was active, `false` if it was missing or expired.
    ///
    /// A `ttl` of [`Ttl::ZERO`] removes the field instead of extending it, and
    /// reports whether it was there to remove.
    fn expire_field(
        &self,
        session_id: &Id,
        field: &str,
        ttl: Ttl,
    ) -> impl Future<Output = Result<bool, Error>> + Send;
}
