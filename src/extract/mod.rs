use std::sync::Arc;

use axum_core::extract::FromRequestParts;
use http::{StatusCode, request::Parts};
use tower_cookies::Cookies;

use crate::Session;
use crate::session::Inner;
use crate::store::SessionStore;

/// Axum extractor for [`Session`].
impl<S, T> FromRequestParts<S> for Session<T>
where
    S: Sync + Send,
    T: SessionStore,
{
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let session_inner = parts.extensions.get::<Arc<Inner<T>>>().ok_or_else(|| {
            tracing::error!("session layer not found in the request extensions");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Session not found in the request",
            )
        })?;

        let cookies_ext = parts.extensions.get::<Cookies>().ok_or_else(|| {
            tracing::error!("cookies not found in the request extensions");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cookies not found in the request",
            )
        })?;

        session_inner.init_from_cookies(cookies_ext);

        Ok(Session::new(Arc::clone(session_inner)))
    }
}
