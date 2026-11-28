//! Session management for web applications.

mod cookie_options;
pub use cookie_options::CookieOptions;

mod id;
pub use id::Id;
#[cfg(feature = "moka-store")]
pub(crate) use id::LEN as ID_LEN;
// Only the Scylla store maps a presented id to a stored one.
#[cfg(feature = "scylla-store")]
pub(crate) use id::MappingId;

use crate::store;
use crate::store::{SessionMap, SessionStore, Ttl};
use parking_lot::Mutex;
use serde::{Serialize, de::DeserializeOwned};
use std::fmt::{self, Debug};
use std::sync::{Arc, OnceLock};
use thiserror::Error;
use tower_cookies::Cookies;

#[derive(Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error("Session has not been initialized")]
    Uninitialized,
}

type Result<T> = std::result::Result<T, Error>;

/// A parsed on-demand session handle.
pub struct Session<S> {
    inner: Arc<Inner<S>>,
}

impl<S> Clone for Session<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S> Debug for Session<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.state.lock();
        f.debug_struct("Session")
            .field("id", &state.id)
            .field("lifecycle", &state.lifecycle)
            .field("cookie_max_age", &state.cookie_max_age)
            .finish_non_exhaustive()
    }
}

impl<S> Session<S>
where
    S: SessionStore,
{
    /// Creates a new `Session` instance.
    #[cfg(feature = "axum")]
    pub(crate) fn new(inner: Arc<Inner<S>>) -> Self {
        Self { inner }
    }

    /// Retrieves the value of a field from the session store.
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "moka-store")]
    /// # mod docs {
    /// use ruts::Session;
    /// use serde::Deserialize;
    /// use ruts::store::moka::MokaStore;
    ///
    /// #[derive(Clone, Deserialize)]
    /// struct User {
    ///     id: i64,
    ///     name: String,
    /// }
    ///
    /// async fn some_handler_could_be_axum(session: Session<MokaStore>) {
    ///     session.get::<User>("user").await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
    /// ```
    #[tracing::instrument(name = "session.get", skip(self), err(level = tracing::Level::DEBUG))]
    pub async fn get<T>(&self, field: &str) -> Result<Option<T>>
    where
        T: Send + Sync + DeserializeOwned,
    {
        match self.id() {
            Some(id) => Ok(self.inner.store.get(&id, field).await?),
            None => {
                tracing::debug!("session not initialized");
                Ok(None)
            }
        }
    }

    /// Retrieves all fields from the session store as a `SessionMap`.
    ///
    /// This method performs one bulk query to the store and returns a wrapper
    /// that allows for lazy, on-demand deserialization of each field.
    #[tracing::instrument(name = "session.get_all", skip(self), err(level = tracing::Level::DEBUG))]
    pub async fn get_all(&self) -> Result<Option<SessionMap>> {
        match self.id() {
            Some(id) => Ok(self.inner.store.get_all(&id).await?),
            None => {
                tracing::debug!("session not initialized");
                Ok(None)
            }
        }
    }

    /// Sets a value in the session store.
    ///
    /// If the field doesn't exist, it will be inserted.
    ///
    /// A `field_ttl` of [`Ttl::ZERO`] means the value must not be stored: the
    /// field is removed if it was there, and nothing is written in its place.
    ///
    /// This does **not** change the cookie's `Max-Age`: the cookie lifetime is
    /// owned by [`CookieOptions::max_age`] and only changed explicitly via
    /// [`Session::set_expiration`]. A field's TTL is its own concern.
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "moka-store")]
    /// # mod docs {
    /// use ruts::Session;
    /// use serde::Serialize;
    /// use ruts::store::moka::MokaStore;
    /// use ruts::store::Ttl;
    ///
    /// #[derive(Serialize)]
    /// struct User {
    ///     id: i64,
    ///     name: String,
    /// }
    ///
    /// async fn some_handler_could_be_axum(session: Session<MokaStore>) {
    ///     let user = User { id: 21342365, name: String::from("Jane Doe") };
    ///
    ///     session.set("app", &user, Ttl::new(3600).unwrap()).await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
    /// ```
    #[tracing::instrument(
        name = "session.set",
        skip(self, value, field_ttl),
        err(level = tracing::Level::DEBUG)
    )]
    pub async fn set<T>(
        &self,
        field: &str,
        value: &T,
        field_ttl: impl Into<S::WriteTtl>,
    ) -> Result<()>
    where
        T: Send + Sync + Serialize,
    {
        let field_ttl = field_ttl.into();
        let (current_id, pending_id) = self.inner.prepare_write();

        match pending_id {
            Some(new_id) => {
                self.inner
                    .store
                    .set_and_rename(&current_id, &new_id, field, value, field_ttl)
                    .await?;
                self.inner.commit_rename(new_id);
            }
            None => {
                self.inner
                    .store
                    .set(&current_id, field, value, field_ttl)
                    .await?;
                self.inner.mark_changed();
            }
        }

        Ok(())
    }

    /// Removes a field along with its value from the session store.
    ///
    /// Returns `true` if the field was there to remove, `false` if it was
    /// missing or had already lapsed.
    ///
    /// If this was the last live field, the session ceases to exist at the
    /// store. The cookie is left as it is (the server remains authoritative;
    /// a presented id with no live fields is simply treated as a fresh session).
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "moka-store")]
    /// # mod docs {
    /// use ruts::Session;
    /// use ruts::store::moka::MokaStore;
    ///
    /// async fn some_handler_could_be_axum(session: Session<MokaStore>) {
    ///     session.remove("user").await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
    /// ```
    #[tracing::instrument(name = "session.remove", skip(self), err(level = tracing::Level::DEBUG))]
    pub async fn remove(&self, field: &str) -> Result<bool> {
        let id = self.id().ok_or(Error::Uninitialized)?;
        let removed = self.inner.store.remove(&id, field).await?;
        if removed {
            self.inner.mark_changed();
        }

        Ok(removed)
    }

    /// Deletes the entire session from the store.
    ///
    /// Returns `true` if the session was successfully deleted. The middleware
    /// emits a clearing cookie (`Max-Age=0`) on the response.
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "moka-store")]
    /// # mod docs {
    /// use ruts::Session;
    /// use ruts::store::moka::MokaStore;
    ///
    /// async fn some_handler_could_be_axum(session: Session<MokaStore>) {
    ///     let deleted = session.delete().await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
    /// ```
    #[tracing::instrument(name = "session.delete", skip(self), err(level = tracing::Level::DEBUG))]
    pub async fn delete(&self) -> Result<bool> {
        let id = self.id().ok_or(Error::Uninitialized)?;
        let deleted = self.inner.store.delete(&id).await?;
        if deleted {
            self.inner.mark_deleted();
        }

        Ok(deleted)
    }

    /// Extends the TTL of a specific `field` belonging to the session.
    ///
    /// Returns `true` if the field existed and was active, `false` if it was
    /// missing or expired. A `ttl` of [`Ttl::ZERO`] removes the field instead
    /// of extending it, and still reports whether it was there to remove.
    ///
    /// This re-TTLs the named field only; it does not touch other fields or
    /// reissue the cookie. Call [`Session::set_expiration`] to reissue the
    /// cookie with a new `Max-Age`.
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "moka-store")]
    /// # mod docs {
    /// use ruts::Session;
    /// use ruts::store::Ttl;
    /// use ruts::store::moka::MokaStore;
    ///
    /// async fn some_handler_could_be_axum(session: Session<MokaStore>) {
    ///     session.expire_field("user", Ttl::new(3600).unwrap()).await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
    /// ```
    #[tracing::instrument(
        name = "session.expire_field",
        skip(self, ttl),
        err(level = tracing::Level::DEBUG)
    )]
    pub async fn expire_field(&self, field: &str, ttl: Ttl) -> Result<bool> {
        let id = self.id().ok_or(Error::Uninitialized)?;
        let expired = self.inner.store.expire_field(&id, field, ttl).await?;
        if expired {
            self.inner.mark_changed();
        }

        Ok(expired)
    }

    /// Overrides the cookie's `Max-Age` for this request cycle and schedules
    /// the cookie to be reissued on the response.
    ///
    /// The response cookie built by the middleware will use this value instead
    /// of [`CookieOptions::max_age`]. This is the only way a caller influences
    /// cookie lifetime — it is never derived implicitly from field TTLs.
    pub fn set_expiration(&self, seconds: u64) {
        let mut state = self.inner.state.lock();
        state.cookie_max_age = Some(seconds);
        state.reissue_cookie = true;
        if state.lifecycle != SessionLifecycle::Deleted {
            state.lifecycle = SessionLifecycle::Changed;
        }
    }

    /// Regenerates the session with a new ID.
    ///
    /// Returns the new session ID if successful.
    ///
    /// ## Example
    ///
    /// ```rust
    /// # #[cfg(feature = "moka-store")]
    /// # mod docs {
    /// use ruts::Session;
    /// use ruts::store::moka::MokaStore;
    ///
    /// async fn some_handler_could_be_axum(session: Session<MokaStore>) {
    ///     let id = session.regenerate().await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
    /// ```
    ///
    /// **Note**: This does not renew any field's expiry.
    #[tracing::instrument(
        name = "session.regenerate",
        skip(self),
        err(level = tracing::Level::DEBUG)
    )]
    pub async fn regenerate(&self) -> Result<Option<Id>> {
        let (old_id, new_id) = {
            let state = self.inner.state.lock();
            let old_id = state.stamped_id().ok_or(Error::Uninitialized)?;
            // A renamed id always reaches the client, so it carries the lifetime.
            let new_id = old_id.successor().with_issued_max_age(state.cookie_max_age);
            (old_id, new_id)
        };

        let renamed = self.inner.store.rename_session_id(&old_id, &new_id).await?;

        if renamed {
            self.inner.commit_rename(new_id.clone());
            return Ok(Some(new_id));
        }

        Ok(None)
    }

    /// Prepares a new session ID to be used in the next store write.
    /// The new ID will be used to rename the current session (if it exists) when
    /// the next set operation is performed.
    ///
    /// ## Example
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "moka-store")]
    /// # mod docs {
    /// use ruts::Session;
    /// use ruts::store::Ttl;
    /// use ruts::store::moka::MokaStore;
    ///
    /// async fn some_handler_could_be_axum(session: Session<MokaStore>) {
    ///     let new_id = session.prepare_regenerate();
    ///     // The next set operation will use this new ID
    ///     session.set("field", &"value", Ttl::new(3600).unwrap()).await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
    /// ```
    pub fn prepare_regenerate(&self) -> Id {
        let mut state = self.inner.state.lock();
        if let Some(current_id) = state.id.as_ref() {
            let new_id = current_id.successor();
            state.pending_id = Some(new_id.clone());
            new_id
        } else {
            let id = state.get_or_create_id();
            id.with_issued_max_age(state.issued_max_age())
        }
    }

    /// Returns the session ID, if it exists.
    pub fn id(&self) -> Option<Id> {
        self.inner.state.lock().stamped_id()
    }

    /// Returns the cookie `Max-Age`, if configured.
    pub fn cookie_max_age(&self) -> Option<u64> {
        self.inner.state.lock().cookie_max_age
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionLifecycle {
    Clean,
    Changed,
    Deleted,
}

struct SessionState {
    lifecycle: SessionLifecycle,
    reissue_cookie: bool,
    id: Option<Id>,
    pending_id: Option<Id>,
    /// Cookie `Max-Age`: `Some(seconds)` persistent, `None` session cookie.
    cookie_max_age: Option<u64>,
}

impl SessionState {
    fn issued_max_age(&self) -> Option<u64> {
        if self.reissue_cookie {
            self.cookie_max_age
        } else {
            None
        }
    }

    fn stamped_id(&self) -> Option<Id> {
        let id = self.id.clone()?;
        Some(id.with_issued_max_age(self.issued_max_age()))
    }

    fn get_or_create_id(&mut self) -> Id {
        if let Some(id) = self.id.as_ref() {
            return id.clone();
        }

        let id = Id::new();
        self.reissue_cookie = true;
        self.id = Some(id.clone());
        id
    }
}

pub(crate) struct Inner<T> {
    state: Mutex<SessionState>,
    cookies: OnceLock<Cookies>,
    cookie_options: Arc<CookieOptions>,
    store: Arc<T>,
}

impl<T> Inner<T> {
    pub(crate) fn new(store: Arc<T>, cookie_options: Arc<CookieOptions>) -> Self {
        let cookie_max_age = cookie_options.max_age;
        Self {
            state: Mutex::new(SessionState {
                lifecycle: SessionLifecycle::Clean,
                reissue_cookie: false,
                id: None,
                pending_id: None,
                cookie_max_age,
            }),
            cookies: OnceLock::new(),
            cookie_options,
            store,
        }
    }

    /// Initializes the session from request cookies on first extraction.
    ///
    /// Subsequent extractions within the same request are no-ops so mutations
    /// (such as `regenerate` or `set` in middleware) are never clobbered.
    #[cfg(feature = "axum")]
    pub(crate) fn init_from_cookies(&self, cookies: &Cookies) {
        if self.cookies.set(cookies.clone()).is_err() {
            return;
        }

        if let Some(cookie) = self.cookie_options.get_cookie(cookies) {
            let session_id = cookie
                .value()
                .parse::<Id>()
                .map_err(|err| tracing::warn!(err = %err, "malformed session id"))
                .ok();
            self.state.lock().id = session_id;
        }
    }

    /// Acquires the current `Id` (minting one if needed) and peeks any staged rename `Id`.
    ///
    /// The staged `Id` is left in place until the store write succeeds so a transient
    /// failure does not drop the pending rename.
    fn prepare_write(&self) -> (Id, Option<Id>) {
        let mut state = self.state.lock();
        let current = state.get_or_create_id();
        let current = current.with_issued_max_age(state.issued_max_age());
        let pending = state
            .pending_id
            .clone()
            .map(|id| id.with_issued_max_age(state.cookie_max_age));
        (current, pending)
    }

    fn commit_rename(&self, new_id: Id) {
        let mut state = self.state.lock();
        if state.pending_id.as_ref() == Some(&new_id) {
            state.pending_id = None;
        }
        state.id = Some(new_id);
        state.reissue_cookie = true;
        state.lifecycle = SessionLifecycle::Changed;
    }

    fn mark_changed(&self) {
        self.state.lock().lifecycle = SessionLifecycle::Changed;
    }

    fn mark_deleted(&self) {
        let mut state = self.state.lock();
        state.lifecycle = SessionLifecycle::Deleted;
        state.id = None;
        state.pending_id = None;
        state.reissue_cookie = false;
    }

    pub(crate) fn apply_response_cookies(&self) {
        let Some(cookies) = self.cookies.get() else {
            return;
        };

        let (lifecycle, reissue, id, max_age) = {
            let state = self.state.lock();
            (
                state.lifecycle,
                state.reissue_cookie,
                state.id.clone(),
                state.cookie_max_age,
            )
        };

        match lifecycle {
            SessionLifecycle::Deleted => self.cookie_options.remove_cookie(cookies),
            SessionLifecycle::Changed if reissue => {
                if let Some(id) = id {
                    self.cookie_options.apply_cookie(&id, max_age, cookies);
                }
            }
            _ => {}
        }
    }
}
