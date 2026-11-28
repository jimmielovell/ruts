//! Session management middleware for tower applications.
//!
//! This module provides [`SessionLayer`] for integrating
//! session management into tower applications.

use crate::store::SessionStore;
use crate::{CookieOptions, session::Inner};
use http::{Request, Response};
use pin_project_lite::pin_project;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use tower::{Layer, Service};

/// A Tower middleware to use [`Session`](crate::Session).
#[derive(Debug)]
pub struct SessionService<S, T> {
    inner: S,
    cookie_options: Arc<CookieOptions>,
    store: Arc<T>,
}

impl<S: Clone, T> Clone for SessionService<S, T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            cookie_options: Arc::clone(&self.cookie_options),
            store: Arc::clone(&self.store),
        }
    }
}

impl<ReqBody, ResBody, S, T> Service<Request<ReqBody>> for SessionService<S, T>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>>,
    T: SessionStore,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ResponseFuture<S::Future, T>;

    #[inline]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<ReqBody>) -> Self::Future {
        let inner_session = Arc::new(Inner::new(
            Arc::clone(&self.store),
            Arc::clone(&self.cookie_options),
        ));
        req.extensions_mut().insert(Arc::clone(&inner_session));

        ResponseFuture {
            future: self.inner.call(req),
            inner_session,
        }
    }
}

/// Layer to apply [`SessionService`] middleware.
///
/// Defaults to [`CookieOptions::default()`] if [`SessionLayer::with_cookie_options`]
/// is not called.
///
/// # Example
///
/// ```rust
/// # #[cfg(feature = "moka-store")]
/// # fn docs() {
/// use ruts::{CookieOptions, SessionLayer};
/// use ruts::store::moka::MokaStoreBuilder;
/// use std::sync::Arc;
///
/// let cookie_options = CookieOptions::build()
///     .name("test_sess")
///     .http_only(true)
///     .same_site(cookie::SameSite::Lax)
///     .secure(true)
///     .max_age(60)
///     .path("/");
/// let store = MokaStoreBuilder::new().build();
/// let session_layer = SessionLayer::new(Arc::new(store))
///     .with_cookie_options(cookie_options);
/// # }
/// # fn main() {}
/// ```
#[derive(Debug)]
pub struct SessionLayer<T> {
    cookie_options: Arc<CookieOptions>,
    store: Arc<T>,
}

impl<T> Clone for SessionLayer<T> {
    fn clone(&self) -> Self {
        Self {
            cookie_options: Arc::clone(&self.cookie_options),
            store: Arc::clone(&self.store),
        }
    }
}

impl<T> SessionLayer<T>
where
    T: SessionStore,
{
    /// Creates a new session manager layer with [`CookieOptions::default()`].
    pub fn new(store: Arc<T>) -> Self {
        Self {
            cookie_options: Arc::new(CookieOptions::default()),
            store,
        }
    }

    /// Sets the cookie options for the session manager.
    pub fn with_cookie_options(mut self, options: CookieOptions) -> Self {
        self.cookie_options = Arc::new(options);
        self
    }
}

impl<S, T> Layer<S> for SessionLayer<T>
where
    T: SessionStore,
{
    type Service = SessionService<S, T>;

    fn layer(&self, inner: S) -> Self::Service {
        SessionService {
            inner,
            cookie_options: Arc::clone(&self.cookie_options),
            store: Arc::clone(&self.store),
        }
    }
}

pin_project! {
    /// Response future for [`SessionService`].
    pub struct ResponseFuture<F, T> {
        #[pin]
        future: F,
        inner_session: Arc<Inner<T>>,
    }
}

impl<F, Body, E, T> Future for ResponseFuture<F, T>
where
    F: Future<Output = Result<Response<Body>, E>>,
    T: SessionStore,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let res = ready!(this.future.poll(cx)?);

        this.inner_session.apply_response_cookies();

        Poll::Ready(Ok(res))
    }
}
