use axum::{
    Json, Router,
    extract::Query,
    http::HeaderMap,
    routing::{get, head, post},
};
use dagaz_protocol::{PairResponse, Quality};
use dagaz_windows::{ClientError, ServerConnection};
use std::collections::HashMap;
use uuid::Uuid;

#[tokio::test]
async fn catalog_query_and_pinned_quality() {
    let id = Uuid::new_v4();
    let app = Router::new()
        .route(
            "/api/v1/pair",
            post(|| async {
                (
                    axum::http::StatusCode::CREATED,
                    Json(PairResponse {
                        device_id: Uuid::new_v4(),
                        token: "a".repeat(64),
                    }),
                )
            }),
        )
        .route(
            "/api/v1/tracks",
            get(
                |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    assert!(headers.contains_key("authorization"));
                    assert_eq!(q.get("q").unwrap(), "Ночь & день");
                    assert_eq!(q.get("cursor").unwrap(), "opaque+cursor");
                    Json(serde_json::json!({"items": [], "next_cursor": "another"}))
                },
            ),
        )
        .route(
            "/api/v1/tracks/{id}/media",
            head(|Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q.get("revision").unwrap(), "7");
                if q.get("quality").unwrap() == "low" {
                    return (axum::http::StatusCode::TOO_EARLY, HeaderMap::new());
                }
                let mut headers = HeaderMap::new();
                for (name, value) in [
                    ("content-length", "4096"),
                    ("etag", "\"original\""),
                    ("accept-ranges", "bytes"),
                    ("x-effective-quality", "original"),
                    ("content-location", "https://example.invalid/audio"),
                ] {
                    headers.insert(name, value.parse().unwrap());
                }
                headers.insert("x-content-sha256", "a".repeat(64).parse().unwrap());
                (axum::http::StatusCode::OK, headers)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let session = ServerConnection::pair(address, "fixture", "Windows")
        .await
        .unwrap();
    let page = session
        .tracks("Ночь & день", Some("opaque+cursor"), None, None)
        .await
        .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("another"));
    let media = session.media(id, 7, Quality::High).await.unwrap();
    assert_eq!(media.effective_quality, Quality::Original);
    assert!(media.url.ends_with("revision=7&quality=original"));
    assert!(media.url.starts_with(session.base_url().as_str()));
    assert!(matches!(
        session.media(id, 7, Quality::Low).await,
        Err(ClientError::Preparing)
    ));
    server.abort();
}
