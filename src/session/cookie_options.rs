use crate::Id;
use cookie::SameSite;
use cookie::time::Duration;
#[cfg(feature = "signed")]
use std::sync::Arc;
#[cfg(feature = "signed")]
use tower_cookies::Key;
use tower_cookies::{Cookie, Cookies};

/// Configuration options for session cookies.
///
/// `max_age` is the single source of truth for the cookie's lifetime; it is
/// never derived from field TTLs. `Some(seconds)` emits a persistent cookie
/// with that `Max-Age`; `None` emits a session cookie (no `Max-Age`, cleared
/// when the browser closes).
///
/// # Example
///
/// ```rust
/// use ruts::CookieOptions;
///
/// let cookie_options = CookieOptions::build()
///         .name("test_sess")
///         .http_only(true)
///         .same_site(cookie::SameSite::Lax)
///         .secure(true)
///         .max_age(60)
///         .path("/");
/// ```
#[derive(Clone, Debug)]
pub struct CookieOptions {
    pub http_only: bool,
    pub name: &'static str,
    pub domain: Option<&'static str>,
    pub path: Option<&'static str>,
    pub same_site: SameSite,
    pub secure: bool,
    /// `Some(seconds)` = persistent cookie with that `Max-Age`; `None` = session cookie.
    pub max_age: Option<u64>,
    #[cfg(feature = "signed")]
    pub signing_key: Option<Arc<Key>>,
}

impl Default for CookieOptions {
    fn default() -> Self {
        Self {
            http_only: true,
            name: "id",
            domain: None,
            path: None,
            same_site: SameSite::Lax,
            secure: true,
            max_age: Some(10 * 60),
            #[cfg(feature = "signed")]
            signing_key: None,
        }
    }
}

impl CookieOptions {
    /// Creates a new `CookieOptions` with default values.
    pub fn build() -> Self {
        Self::default()
    }

    /// Sets the name of the cookie.
    pub fn name(mut self, name: &'static str) -> Self {
        self.name = name;
        self
    }

    pub fn http_only(mut self, http_only: bool) -> Self {
        self.http_only = http_only;
        self
    }

    pub fn same_site(mut self, same_site: SameSite) -> Self {
        self.same_site = same_site;
        self
    }

    pub fn secure(mut self, secure: bool) -> Self {
        self.secure = secure;
        self
    }

    pub fn domain(mut self, domain: &'static str) -> Self {
        self.domain = Some(domain);
        self
    }

    pub fn path(mut self, path: &'static str) -> Self {
        self.path = Some(path);
        self
    }

    /// Sets a persistent cookie `Max-Age`, in seconds.
    pub fn max_age(mut self, seconds: u64) -> Self {
        self.max_age = Some(seconds);
        self
    }

    /// Makes this a session cookie: no `Max-Age` is emitted, so the browser
    /// clears it when it closes.
    pub fn session_cookie(mut self) -> Self {
        self.max_age = None;
        self
    }

    #[cfg(feature = "signed")]
    pub fn signing_key(mut self, key: Key) -> Self {
        self.signing_key = Some(Arc::new(key));
        self
    }

    #[cfg(feature = "axum")]
    pub(crate) fn get_cookie<'a>(&self, cookies: &'a Cookies) -> Option<Cookie<'a>> {
        #[cfg(feature = "signed")]
        if let Some(signing_key) = &self.signing_key {
            return cookies.signed(signing_key).get(self.name);
        }

        cookies.get(self.name)
    }

    pub(crate) fn apply_cookie(&self, id: &Id, max_age: Option<u64>, cookies: &Cookies) {
        let mut builder = Cookie::build((self.name, id.to_string()))
            .secure(self.secure)
            .http_only(self.http_only)
            .same_site(self.same_site);

        if let Some(seconds) = max_age {
            let seconds = seconds.min(i64::MAX as u64) as i64;
            builder = builder.max_age(Duration::seconds(seconds));
        }

        if let Some(domain) = self.domain {
            builder = builder.domain(domain);
        }

        if let Some(path) = self.path {
            builder = builder.path(path);
        }

        let cookie = builder.build();

        #[cfg(feature = "signed")]
        if let Some(key) = &self.signing_key {
            cookies.signed(key).add(cookie);
            return;
        }

        cookies.add(cookie);
    }

    pub(crate) fn remove_cookie(&self, cookies: &Cookies) {
        let mut removal = Cookie::build(self.name);
        if let Some(path) = self.path {
            removal = removal.path(path);
        }
        if let Some(domain) = self.domain {
            removal = removal.domain(domain);
        }
        cookies.remove(removal.build());
    }
}
