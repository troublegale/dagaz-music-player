use dagaz_protocol::Patch;
use dagaz_windows::editor::{collect_upload_files, edited_text};

#[test]
fn folder_import_keeps_same_names_and_ignores_aliases() {
    let root = tempfile::tempdir().unwrap();
    for folder in ["one", "two"] {
        std::fs::create_dir(root.path().join(folder)).unwrap();
        std::fs::write(root.path().join(folder).join("song.mp3"), b"fixture").unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.path(), root.path().join("one").join("loop")).unwrap();
    #[cfg(windows)]
    let _ = std::os::windows::fs::symlink_dir(root.path(), root.path().join("one").join("loop"));
    let files = collect_upload_files(&[root.path().into(), root.path().join("one/song.mp3")]);
    let files = files.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .all(|path| path.file_name().unwrap() == "song.mp3")
    );
}

#[test]
fn untouched_tags_and_explicit_clear_are_distinct() {
    assert_eq!(edited_text("before", "before"), Patch::Missing);
    assert_eq!(edited_text("", "before"), Patch::Clear);
    assert_eq!(edited_text("Новый", "before"), Patch::Set("Новый".into()));
}

#[tokio::test]
async fn interrupted_chunk_resumes_without_resending_acknowledged_bytes() {
    use axum::{
        Json, Router,
        body::Bytes,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::{patch, post},
    };
    use dagaz_windows::{ClientError, ServerConnection, UploadDraft};
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;
    let id = Uuid::new_v4();
    let total = 1024 * 1024 + 17;
    let confirmed = Arc::new(Mutex::new(Vec::<u8>::new()));
    let keys = Arc::new(Mutex::new(Vec::<String>::new()));
    let state_response = move |offset| json!({"id":id,"offset":offset,"total_bytes":total,"expires_at":"2027-01-01T00:00:00Z","status":"uploading"});
    let app = Router::new()
        .route("/api/v1/pair", post(|| async { (StatusCode::CREATED, Json(json!({"device_id":Uuid::new_v4(),"token":"a".repeat(64)}))) }))
        .route("/api/v1/uploads", post({
            let keys = keys.clone();
            move |State(received): State<Arc<Mutex<Vec<u8>>>>, headers: HeaderMap| {
                let keys = keys.clone();
                async move {
                    keys.lock().unwrap().push(headers["Idempotency-Key"].to_str().unwrap().to_owned());
                    (StatusCode::CREATED, Json(state_response(received.lock().unwrap().len())))
                }
            }
        }))
        .route("/api/v1/uploads/{id}", patch(move |State(received): State<Arc<Mutex<Vec<u8>>>>, headers: HeaderMap, body: Bytes| async move {
            let mut received = received.lock().unwrap();
            let start = headers["Upload-Offset"].to_str().unwrap().parse::<usize>().unwrap();
            assert_eq!(start, received.len());
            received.extend_from_slice(&body);
            let status = if start == 0 { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK };
            (status, Json(state_response(received.len())))
        }))
        .route("/api/v1/uploads/{id}/complete", post(|| async {
            (StatusCode::ACCEPTED, Json(json!({"id":Uuid::new_v4(),"kind":"import","status":"succeeded","result":null,"errors":[]})))
        })).with_state(confirmed.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = ServerConnection::pair(url, "fixture", "PC").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test.mp3");
    let bytes = (0..total)
        .map(|value| (value % 251) as u8)
        .collect::<Vec<_>>();
    std::fs::write(&file, &bytes).unwrap();
    let draft = UploadDraft::open(file).await.unwrap();
    assert!(matches!(
        draft.send(&server).await,
        Err(ClientError::ServerUnavailable)
    ));
    let progress = Mutex::new(Vec::new());
    draft
        .send_with_progress(&server, |offset, _| progress.lock().unwrap().push(offset))
        .await
        .unwrap();
    assert_eq!(progress.into_inner().unwrap(), vec![1024 * 1024, total]);
    assert_eq!(*confirmed.lock().unwrap(), bytes);
    let keys = keys.lock().unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
    task.abort();
}
