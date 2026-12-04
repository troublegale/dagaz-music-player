mod common;

use axum::{body::Body, http::Request};
use common::TestServer;
use dagaz_protocol::{JobStatus, ManifestCreated, PlaybackState, UploadState};
use dagaz_server::{maintenance, open_database, open_state, router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;
use uuid::Uuid;

#[tokio::test]
async fn backup_recovery_and_cleanup_preserve_referenced_objects() {
    let mut server = TestServer::spawn().await;
    let audio = common::audio::import(&server, "tone.flac").await;
    server.pause_jobs().await;
    let interrupted: String = sqlx::query_scalar(
        "UPDATE jobs SET status='running',attempts=8
         WHERE id=(SELECT id FROM jobs WHERE kind='transcode' LIMIT 1) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    server.restart().await;
    assert!(matches!(
        common::audio::finished(&server, interrupted.parse().unwrap())
            .await
            .status,
        JobStatus::Succeeded
    ));
    let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM jobs WHERE id=?")
        .bind(interrupted)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(attempts, 9);
    server.pause_jobs().await;
    let other = common::audio::seed(&server, "pcm.wav").await;
    let artwork: Value = server
        .http
        .post(format!("{}/api/v1/artworks", server.url))
        .bearer_auth(&server.token)
        .header("Content-Type", "image/png")
        .body(include_bytes!("../../../fixtures/artwork/cover.png").as_slice())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let artwork = artwork["id"].as_str().unwrap();
    sqlx::query("UPDATE tracks SET data_json=json_set(data_json,'$.artwork_id',?) WHERE id=?")
        .bind(artwork)
        .bind(audio.id.to_string())
        .execute(&server.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE playback SET state_json=json_set(state_json,
         '$.owner_device_id',(SELECT id FROM devices LIMIT 1),'$.paused',json('false'))",
    )
    .execute(&server.db)
    .await
    .unwrap();
    let playlist: Value = server
        .http
        .post(format!("{}/api/v1/playlists", server.url))
        .bearer_auth(&server.token)
        .header("Idempotency-Key", Uuid::new_v4().to_string())
        .json(&json!({"name":"Metro"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let playlist = playlist["id"].as_str().unwrap();
    let order = [audio.id, other.id, audio.id];
    server
        .http
        .put(format!("{}/api/v1/playlists/{playlist}/tracks", server.url))
        .bearer_auth(&server.token)
        .header("Idempotency-Key", Uuid::new_v4().to_string())
        .json(&json!({"expected_revision":1,"track_ids":order}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let generation: String =
        sqlx::query_scalar("SELECT value FROM server_meta WHERE key='generation'")
            .fetch_one(&server.db)
            .await
            .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let copy = temp.path().join("backup");
    let health = maintenance::doctor(&server.config).await.unwrap();
    assert!(health.sqlite_ok && health.rustfs_accessible);
    maintenance::backup(&server.config, &copy).await.unwrap();
    assert!(maintenance::backup(&server.config, &copy).await.is_err());
    let mut target = server.config.clone();
    target.data_dir = temp.path().join("restore");
    target.s3_bucket = format!("dagaz-restore-{}", Uuid::new_v4());
    server
        .s3
        .create_bucket()
        .bucket(&target.s3_bucket)
        .send()
        .await
        .unwrap();
    let corrupt = copy.join("config.json");
    let config_bytes = std::fs::read(&corrupt).unwrap();
    std::fs::write(&corrupt, b"damaged").unwrap();
    assert!(maintenance::restore(&target, &copy).await.is_err());
    assert!(!target.data_dir.join("dagaz.sqlite").exists());
    std::fs::write(&corrupt, config_bytes).unwrap();
    maintenance::restore(&target, &copy).await.unwrap();
    assert!(maintenance::restore(&target, &copy).await.is_err());
    let restored = open_database(&target).await.unwrap();
    let rotated: String =
        sqlx::query_scalar("SELECT value FROM server_meta WHERE key='generation'")
            .fetch_one(&restored)
            .await
            .unwrap();
    assert_ne!(rotated, generation);
    let state: String = sqlx::query_scalar("SELECT state_json FROM playback WHERE id=1")
        .fetch_one(&restored)
        .await
        .unwrap();
    let playback: PlaybackState = serde_json::from_str(&state).unwrap();
    assert!(playback.paused && playback.owner_device_id.is_none());
    assert_eq!(playback.epoch, 2);
    let restored_order: Vec<String> = sqlx::query_scalar(
        "SELECT track_id FROM playlist_entries WHERE playlist_id=? ORDER BY position",
    )
    .bind(playlist)
    .fetch_all(&restored)
    .await
    .unwrap();
    assert_eq!(restored_order, order.map(|id| id.to_string()));
    for (id, name) in [(audio.id, "tone.flac"), (other.id, "pcm.wav")] {
        let (key, sha): (String, String) = sqlx::query_as(
            "SELECT object_key,sha256 FROM media_revisions WHERE track_id=? AND quality='original'",
        )
        .bind(id.to_string())
        .fetch_one(&restored)
        .await
        .unwrap();
        let object = server
            .s3
            .get_object()
            .bucket(&target.s3_bucket)
            .key(&key)
            .send()
            .await
            .unwrap();
        let original = common::audio::fixture(name);
        assert_eq!(sha, format!("{:x}", Sha256::digest(&original)));
        assert_eq!(object.metadata().unwrap()["sha256"], sha);
        assert_eq!(
            object.body.collect().await.unwrap().into_bytes().as_ref(),
            original
        );
        server
            .s3
            .delete_object()
            .bucket(&target.s3_bucket)
            .key(key)
            .send()
            .await
            .unwrap();
    }
    for size in ["original", "256"] {
        let key = format!("artworks/{artwork}/{size}");
        let object = server
            .s3
            .get_object()
            .bucket(&target.s3_bucket)
            .key(&key)
            .send()
            .await
            .unwrap()
            .body
            .collect()
            .await
            .unwrap()
            .into_bytes();
        assert_eq!(
            object.as_ref(),
            std::fs::read(copy.join("objects").join(&key)).unwrap()
        );
        server
            .s3
            .delete_object()
            .bucket(&target.s3_bucket)
            .key(key)
            .send()
            .await
            .unwrap();
    }
    restored.close().await;
    server
        .s3
        .delete_bucket()
        .bucket(&target.s3_bucket)
        .send()
        .await
        .unwrap();
    server.finish().await;
}

#[tokio::test]
async fn collection_respects_leases_and_live_manifests() {
    let mut server = TestServer::spawn().await;
    server.pause_jobs().await;
    let track = common::audio::seed(&server, "pcm.wav").await;
    let key = format!("tracks/{}/1/original", track.id);
    let manifest: ManifestCreated = server
        .http
        .post(format!("{}/api/v1/download-manifests", server.url))
        .bearer_auth(&server.token)
        .header("Idempotency-Key", Uuid::new_v4().to_string())
        .json(&json!({"kind":"track","id":track.id,"quality":"original"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let state = open_state(server.config.clone(), server.db.clone(), server.s3.clone())
        .await
        .unwrap();
    let active = router(state.clone())
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/tracks/{}/media?revision=1&quality=original",
                    track.id
                ))
                .header("Authorization", format!("Bearer {}", server.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(active.status(), 200);
    let deletion = server
        .http
        .delete(format!("{}/api/v1/tracks/{}", server.url, track.id))
        .bearer_auth(&server.token)
        .header("Idempotency-Key", Uuid::new_v4().to_string())
        .json(&json!({"expected_revision":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(deletion.status(), 204);
    let orphan = format!("tracks/{}/1/original", Uuid::new_v4());
    let foreign = "tracks/unmanaged/file";
    for candidate in [&orphan, foreign] {
        server
            .s3
            .put_object()
            .bucket(&server.config.s3_bucket)
            .key(candidate)
            .body(vec![42].into())
            .send()
            .await
            .unwrap();
    }
    let multipart = server
        .s3
        .create_multipart_upload()
        .bucket(&server.config.s3_bucket)
        .key(&orphan)
        .send()
        .await
        .unwrap();
    assert!(multipart.upload_id().is_some());
    let upload = json!({"filename":"expired.wav","total_bytes":1,"sha256":format!("{:x}", Sha256::digest([42]))});
    let created: UploadState = server
        .http
        .post(format!("{}/api/v1/uploads", server.url))
        .bearer_auth(&server.token)
        .header("Idempotency-Key", Uuid::new_v4().to_string())
        .json(&upload)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let staging = server
        .config
        .data_dir
        .join("staging")
        .join(created.id.to_string());
    assert!(staging.exists());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 2 * 86_400;
    sqlx::query("UPDATE download_manifests SET expires_at=? WHERE id=?")
        .bind(now + 60)
        .bind(manifest.id.to_string())
        .execute(&server.db)
        .await
        .unwrap();
    maintenance::collect(&state, now).await.unwrap();
    assert!(object_exists(&server, &key).await);
    assert!(!object_exists(&server, &orphan).await);
    assert!(object_exists(&server, foreign).await);
    assert!(!staging.exists());
    let multiparts = server
        .s3
        .list_multipart_uploads()
        .bucket(&server.config.s3_bucket)
        .send()
        .await
        .unwrap();
    assert!(multiparts.uploads().is_empty());
    sqlx::query("UPDATE download_manifests SET expires_at=? WHERE id=?")
        .bind(now - 1)
        .bind(manifest.id.to_string())
        .execute(&server.db)
        .await
        .unwrap();
    maintenance::collect(&state, now).await.unwrap();
    assert!(object_exists(&server, &key).await);
    let body = axum::body::to_bytes(active.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body.as_ref(), common::audio::fixture("pcm.wav"));
    maintenance::collect(&state, now).await.unwrap();
    assert!(!object_exists(&server, &key).await);
    let status = server
        .http
        .get(format!(
            "{}/api/v1/download-manifests/{}",
            server.url, manifest.id
        ))
        .bearer_auth(&server.token)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 410);
    let status: String = sqlx::query_scalar("SELECT status FROM uploads WHERE id=?")
        .bind(created.id.to_string())
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(status, "expired");

    let mut full = server.config.clone();
    full.min_free_bytes = u64::MAX;
    let app = router(
        open_state(full, server.db.clone(), server.s3.clone())
            .await
            .unwrap(),
    );
    let rejected = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/uploads")
                .header("Authorization", format!("Bearer {}", server.token))
                .header("Idempotency-Key", Uuid::new_v4().to_string())
                .header("Content-Type", "application/json")
                .body(Body::from(upload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status(), 507);
    let uploads: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM uploads")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(uploads, 1);
    server.finish().await;
}

async fn object_exists(server: &TestServer, key: &str) -> bool {
    match server
        .s3
        .head_object()
        .bucket(&server.config.s3_bucket)
        .key(key)
        .send()
        .await
    {
        Ok(_) => true,
        Err(error) => {
            assert_eq!(error.raw_response().unwrap().status().as_u16(), 404);
            false
        }
    }
}
