mod common;

use ruts::store::scylla::ScyllaStoreBuilder;
use scylla::client::session_builder::SessionBuilder;
use std::sync::Arc;

async fn setup_store() -> Arc<ruts::store::scylla::ScyllaStore> {
    let uri = std::env::var("SCYLLA_URI").unwrap_or_else(|_| "127.0.0.1:9042".to_string());
    let session = SessionBuilder::new().known_node(uri).build().await.unwrap();
    let session = Arc::new(session);

    for table in ["ruts_test.t_test", "ruts_test.t_test_ids"] {
        let _ = session
            .query_unpaged(format!("drop table if exists {table}"), &[])
            .await;
    }

    let store = ScyllaStoreBuilder::new(session.clone())
        .keyspace_name("ruts_test")
        .unwrap()
        .table_name("t_test")
        .unwrap()
        .create_table(true)
        .build()
        .await
        .unwrap();

    Arc::new(store)
}

define_session_store_tests!(setup_store);
define_session_store_timing_tests!(setup_store);
define_layered_cold_store_tests!(setup_store);

/// Through the middleware, where the configured `Max-Age` reaches the store.
#[cfg(feature = "axum")]
mod through_the_layer {
    use super::setup_store;
    use axum::body::{Body, to_bytes};
    use axum::{Json, Router, routing::get};
    use http::header::{COOKIE, SET_COOKIE};
    use http::{Request, StatusCode};
    use ruts::store::Ttl;
    use ruts::store::scylla::ScyllaStore;
    use ruts::{CookieOptions, Session, SessionLayer};
    use tower::ServiceExt;
    use tower_cookies::CookieManagerLayer;

    /// What a cookie gets when nothing in the request says otherwise.
    const CONFIGURED_MAX_AGE: u64 = 2;
    const LOGGED_IN_MAX_AGE: u64 = 3600;

    async fn log_in(session: Session<ScyllaStore>) -> StatusCode {
        session.set_expiration(LOGGED_IN_MAX_AGE);
        let ttl = Ttl::new(LOGGED_IN_MAX_AGE as i64).unwrap();
        match session.set("user", &42i64, ttl).await {
            Ok(()) => StatusCode::OK,
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// A brief write on a logged-in session, with no say over the cookie: the
    /// shape of an idempotency record or a one-time code.
    async fn note(session: Session<ScyllaStore>) -> StatusCode {
        let ttl = Ttl::new(1).unwrap();
        match session.set("note", &1i64, ttl).await {
            Ok(()) => StatusCode::OK,
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    async fn whoami(session: Session<ScyllaStore>) -> Json<Option<i64>> {
        Json(session.get("user").await.unwrap())
    }

    async fn app() -> Router {
        let cookie_options = CookieOptions::build()
            .name("test_sess")
            .max_age(CONFIGURED_MAX_AGE)
            .path("/");

        Router::new()
            .route("/log-in", get(log_in))
            .route("/note", get(note))
            .route("/whoami", get(whoami))
            .layer(SessionLayer::new(setup_store().await).with_cookie_options(cookie_options))
            .layer(CookieManagerLayer::new())
    }

    async fn call(app: &Router, uri: &str, cookie: Option<&str>) -> http::Response<Body> {
        let mut request = Request::builder().uri(uri);
        if let Some(cookie) = cookie {
            request = request.header(COOKIE, cookie);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        response
    }

    // A session lengthened by `set_expiration` must not fall back to the
    // configured Max-Age on a later write that does not repeat it: the client
    // still holds the longer cookie, and is still logged in.
    #[tokio::test]
    async fn a_later_write_keeps_a_lengthened_session() {
        let app = app().await;

        let logged_in = call(&app, "/log-in", None).await;
        let set_cookie = logged_in.headers()[SET_COOKIE].to_str().unwrap();
        assert!(
            set_cookie.contains(&format!("Max-Age={LOGGED_IN_MAX_AGE}")),
            "got: {set_cookie}"
        );
        let cookie = set_cookie.split(';').next().unwrap().to_string();

        let noted = call(&app, "/note", Some(&cookie)).await;
        assert!(
            noted.headers().get(SET_COOKIE).is_none(),
            "a plain write leaves the client's cookie alone"
        );

        // Past the configured Max-Age, and past the note's own TTL.
        tokio::time::sleep(std::time::Duration::from_millis(3000)).await;

        let body = to_bytes(call(&app, "/whoami", Some(&cookie)).await.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Option<i64>>(&body).unwrap(),
            Some(42),
            "the session must last as long as the cookie set_expiration gave it"
        );
    }
}
