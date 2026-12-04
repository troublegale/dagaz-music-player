use super::{DAY, PUBLICATION_LOCK, known_key, lock, storage, uuid_component};
use crate::{AppError, AppState};
use std::{path::Path, time::UNIX_EPOCH};

/// Run a collection pass against the configured library. A concurrent writer gets priority.
pub async fn collect(state: &AppState, now: i64) -> Result<(), AppError> {
    let cutoff = now.saturating_sub(DAY);
    {
        let Some(_publication) = lock(&state.config.data_dir, PUBLICATION_LOCK, true)? else {
            return Ok(());
        };
        expire_records(state, now).await?;
        remove_staging(state, now, cutoff).await?;
    }
    for (key, track, revision) in retired_keys(state, now, cutoff).await? {
        if !known_key(&key) {
            continue;
        }
        let Some(_publication) = lock(&state.config.data_dir, PUBLICATION_LOCK, true)? else {
            continue;
        };
        let _readers = state.storage_reads.write().await;
        if reading(state, &key)?
            || active_job(state, &track, Some(revision)).await?
            || sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM manifest_items i
                 JOIN download_manifests d ON d.id=i.manifest_id
                 WHERE i.track_id=? AND i.revision=? AND d.expires_at>?)",
            )
            .bind(&track)
            .bind(revision)
            .bind(now)
            .fetch_one(&state.db)
            .await?
        {
            continue;
        }
        // Remove the reference first. A failed S3 deletion leaves a retryable orphan.
        sqlx::query("DELETE FROM media_revisions WHERE object_key=?")
            .bind(&key)
            .execute(&state.db)
            .await?;
        delete(state, &key).await?;
    }
    remove_orphans(state, cutoff).await?;
    abort_multipart(state, cutoff).await
}

async fn expire_records(state: &AppState, now: i64) -> Result<(), AppError> {
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM download_manifests WHERE expires_at<=?")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM pairing_codes WHERE expires_at<=?")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE uploads SET status='expired' WHERE status='uploading' AND expires_at<=?")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let keep_after: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT MIN(sequence)-1 FROM changes WHERE created_at>=?),(SELECT MAX(sequence) FROM changes),0)"
    ).bind(now.saturating_sub(30 * DAY)).fetch_one(&mut *tx).await?;
    sqlx::query("DELETE FROM changes WHERE sequence<=?")
        .bind(keep_after)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE server_meta SET value=CAST(MAX(CAST(value AS INTEGER),?) AS TEXT) WHERE key='sync_floor'")
        .bind(keep_after).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn remove_staging(state: &AppState, now: i64, cutoff: i64) -> Result<(), AppError> {
    let dir = state.config.data_dir.join("staging");
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let metadata = entry.metadata().await?;
        let aged = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|age| (age.as_secs() as i64) <= cutoff);
        let expired =
            if uuid_component(name) {
                let upload: Option<(String, i64)> =
                    sqlx::query_as("SELECT status,expires_at FROM uploads WHERE id=?")
                        .bind(name)
                        .fetch_optional(&state.db)
                        .await?;
                match upload {
                    Some((status, expires)) if status == "uploading" => expires <= now,
                    Some((status, _)) => {
                        status == "completed" || status == "expired" || (status == "failed" && aged)
                    }
                    None => aged,
                }
            } else if let Some(job) = staging_job(name) {
                aged && !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=? AND status IN ('queued','running'))"
            ).bind(job).fetch_one(&state.db).await?
            } else {
                false
            };
        if expired {
            remove_file(&entry.path()).await?;
        }
    }
    Ok(())
}

fn staging_job(name: &str) -> Option<&str> {
    if let Some(body) = name.strip_prefix("retag-") {
        let job = body.get(..36)?;
        let track = body.get(36..)?.strip_prefix('-')?;
        return (uuid_component(job) && uuid_component(track)).then_some(job);
    }
    let body = name.strip_prefix("transcode-")?;
    let (job, suffix) = body.split_once('.')?;
    (uuid_component(job) && matches!(suffix, "source" | "mp3")).then_some(job)
}

async fn remove_file(path: &Path) -> Result<(), AppError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn reading(state: &AppState, key: &str) -> Result<bool, AppError> {
    let reads = state
        .active_reads
        .lock()
        .map_err(|_| AppError::internal("Media read registry unavailable"))?;
    Ok(reads.contains_key(key))
}

async fn retired_keys(
    state: &AppState,
    now: i64,
    cutoff: i64,
) -> Result<Vec<(String, String, i64)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT m.object_key,m.track_id,m.revision FROM media_revisions m JOIN tracks t ON t.id=m.track_id
         LEFT JOIN changes c ON c.sequence=t.last_sequence
         WHERE (t.deleted=1 OR t.revision<>m.revision)
         AND COALESCE(m.superseded_at,CASE WHEN t.deleted=1 THEN c.created_at END,m.created_at)<=?
         AND NOT EXISTS(SELECT 1 FROM manifest_items i JOIN download_manifests d ON d.id=i.manifest_id
             WHERE i.track_id=m.track_id AND i.revision=m.revision AND d.expires_at>?)"
    ).bind(cutoff).bind(now).fetch_all(&state.db).await?)
}

async fn active_job(
    state: &AppState,
    track: &str,
    revision: Option<i64>,
) -> Result<bool, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE status IN ('queued','running') AND candidate_track_id=?)
         OR EXISTS(SELECT 1 FROM metadata_items i JOIN jobs j ON i.job_id=j.id
             WHERE j.status IN ('queued','running') AND i.track_id=? AND i.status='pending')
         OR EXISTS(SELECT 1 FROM quality_jobs q JOIN jobs j ON q.job_id=j.id
             WHERE j.status IN ('queued','running') AND q.track_id=? AND (? IS NULL OR q.revision=?))"
    ).bind(track).bind(track).bind(track).bind(revision).bind(revision).fetch_one(&state.db).await?)
}

async fn artwork_retained(state: &AppState, id: &str) -> Result<bool, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tracks WHERE deleted=0 AND json_extract(data_json,'$.artwork_id')=?)
         OR EXISTS(SELECT 1 FROM changes WHERE entity IN ('track','album') AND json_extract(payload_json,'$.artwork_id')=?)
         OR EXISTS(SELECT 1 FROM metadata_jobs m JOIN jobs j ON m.job_id=j.id
             WHERE j.status IN ('queued','running') AND json_extract(m.patch_json,'$.artwork_id')=?)"
    ).bind(id).bind(id).bind(id).fetch_one(&state.db).await?)
}

async fn delete(state: &AppState, key: &str) -> Result<(), AppError> {
    state
        .s3
        .delete_object()
        .bucket(&state.config.s3_bucket)
        .key(key)
        .send()
        .await
        .map_err(|_| storage())?;
    Ok(())
}

async fn remove_orphans(state: &AppState, cutoff: i64) -> Result<(), AppError> {
    for prefix in ["tracks/", "artworks/"] {
        let mut token = None;
        loop {
            let page = state
                .s3
                .list_objects_v2()
                .bucket(&state.config.s3_bucket)
                .prefix(prefix)
                .set_continuation_token(token)
                .send()
                .await
                .map_err(|_| storage())?;
            for entry in page.contents() {
                let Some(key) = entry.key().filter(|key| known_key(key)) else {
                    continue;
                };
                if entry
                    .last_modified()
                    .is_none_or(|time| time.secs() > cutoff)
                {
                    continue;
                }
                let Some(id) = key.split('/').nth(1) else {
                    continue;
                };
                if referenced(state, prefix, key, id).await? {
                    continue;
                }
                let Some(_publication) = lock(&state.config.data_dir, PUBLICATION_LOCK, true)?
                else {
                    continue;
                };
                let _readers = state.storage_reads.write().await;
                if reading(state, key)?
                    || referenced(state, prefix, key, id).await?
                    || active_job(state, id, None).await?
                {
                    continue;
                }
                if prefix == "artworks/" {
                    sqlx::query("DELETE FROM artworks WHERE id=?")
                        .bind(id)
                        .execute(&state.db)
                        .await?;
                }
                delete(state, key).await?;
            }
            token = page.next_continuation_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
    }
    Ok(())
}

async fn referenced(state: &AppState, prefix: &str, key: &str, id: &str) -> Result<bool, AppError> {
    if prefix == "artworks/" {
        return artwork_retained(state, id).await;
    }
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM media_revisions WHERE object_key=?)")
            .bind(key)
            .fetch_one(&state.db)
            .await?,
    )
}

async fn abort_multipart(state: &AppState, cutoff: i64) -> Result<(), AppError> {
    let (mut key_marker, mut upload_marker) = (None, None);
    loop {
        let page = state
            .s3
            .list_multipart_uploads()
            .bucket(&state.config.s3_bucket)
            .set_key_marker(key_marker)
            .set_upload_id_marker(upload_marker)
            .send()
            .await
            .map_err(|_| storage())?;
        for upload in page.uploads() {
            let (Some(key), Some(id)) = (upload.key(), upload.upload_id()) else {
                continue;
            };
            if !known_key(key) || upload.initiated().is_none_or(|time| time.secs() > cutoff) {
                continue;
            }
            let Some(_publication) = lock(&state.config.data_dir, PUBLICATION_LOCK, true)? else {
                continue;
            };
            if sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE s3_upload_id=? AND status IN ('queued','running'))"
            ).bind(id).fetch_one(&state.db).await? { continue; }
            let result = state
                .s3
                .abort_multipart_upload()
                .bucket(&state.config.s3_bucket)
                .key(key)
                .upload_id(id)
                .send()
                .await;
            if result.is_err_and(|error| {
                error
                    .raw_response()
                    .is_none_or(|response| response.status().as_u16() != 404)
            }) {
                return Err(storage());
            }
        }
        if !page.is_truncated().unwrap_or(false) {
            return Ok(());
        }
        key_marker = Some(page.next_key_marker().ok_or_else(storage)?.to_owned());
        upload_marker = Some(page.next_upload_id_marker().ok_or_else(storage)?.to_owned());
    }
}
