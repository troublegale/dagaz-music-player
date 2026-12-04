use crate::{AppError, AppState, Config, create_s3, open_database};
use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::Response,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Connection, SqliteConnection, SqlitePool, sqlite::SqliteConnectOptions};
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

mod cleanup;
pub use cleanup::collect;

const DB: &str = "dagaz.sqlite";
const CONFIG: &str = "config.json";
const MANIFEST: &str = "manifest.json";
const PUBLICATION_LOCK: &str = ".publication.lock";
const INSTANCE_LOCK: &str = ".server.lock";
const RESTORE_MARKER: &str = ".restore.json";
const DAY: i64 = 86_400;

pub(crate) fn busy() -> AppError {
    AppError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "maintenance_busy",
        "Server maintenance in progress; retry later",
    )
}
fn invalid_backup() -> AppError {
    AppError::invalid("Backup manifest, database or object contents failed validation")
}
fn storage() -> AppError {
    AppError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "storage_unavailable",
        "Cannot access the configured object store",
    )
}

fn lock(dir: &Path, name: &str, exclusive: bool) -> Result<Option<File>, AppError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(name))?;
    let result = if exclusive {
        FileExt::try_lock_exclusive(&file)
    } else {
        FileExt::try_lock_shared(&file)
    };
    match result {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub fn server_lock(config: &Config) -> Result<File, AppError> {
    std::fs::create_dir_all(&config.data_dir)?;
    lock(&config.data_dir, INSTANCE_LOCK, true)?.ok_or_else(busy)
}

pub fn pairing_lock(config: &Config) -> Result<File, AppError> {
    std::fs::create_dir_all(&config.data_dir)?;
    let lock = publication(config)?.ok_or_else(busy)?;
    require_ready(config)?;
    Ok(lock)
}

pub fn require_ready(config: &Config) -> Result<(), AppError> {
    if config.data_dir.join(RESTORE_MARKER).try_exists()? && !config.data_dir.join(DB).is_file() {
        return Err(AppError::invalid(
            "An unfinished restore requires attention",
        ));
    }
    Ok(())
}

pub(crate) fn publication(config: &Config) -> Result<Option<File>, AppError> {
    lock(&config.data_dir, PUBLICATION_LOCK, false)
}

pub(crate) async fn guard_mutation(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let _publication = if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        None
    } else {
        Some(publication(&state.config)?.ok_or_else(busy)?)
    };
    Ok(next.run(request).await)
}

async fn exclusive(config: &Config) -> Result<File, AppError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(file) = lock(&config.data_dir, PUBLICATION_LOCK, true)? {
            return Ok(file);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(busy());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[derive(Debug, Serialize)]
pub struct Doctor {
    pub free_bytes: u64,
    pub available_for_staging: u64,
    pub queued: i64,
    pub running: i64,
    pub failed: i64,
    pub sqlite_ok: bool,
    pub rustfs_accessible: bool,
}

pub async fn doctor(config: &Config) -> Result<Doctor, AppError> {
    let mut db = readonly(&config.data_dir.join(DB)).await?;
    let free_bytes = fs2::available_space(&config.data_dir)?;
    let (queued, running, failed) = sqlx::query_as(
        "SELECT count(*) FILTER(WHERE status='queued'),count(*) FILTER(WHERE status='running'),count(*) FILTER(WHERE status='failed') FROM jobs"
    ).fetch_one(&mut db).await?;
    let sqlite_ok = sqlx::query_scalar::<_, String>("PRAGMA quick_check")
        .fetch_one(&mut db)
        .await?
        == "ok";
    let rustfs_accessible = create_s3(config)?
        .head_bucket()
        .bucket(&config.s3_bucket)
        .send()
        .await
        .is_ok();
    Ok(Doctor {
        free_bytes,
        available_for_staging: free_bytes.saturating_sub(config.min_free_bytes),
        queued,
        running,
        failed,
        sqlite_ok,
        rustfs_accessible,
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    database: DigestEntry,
    config: DigestEntry,
    objects: Vec<Object>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DigestEntry {
    bytes: u64,
    sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
struct Object {
    key: String,
    bytes: i64,
    sha256: String,
}

fn uuid_component(part: &str) -> bool {
    Uuid::parse_str(part).is_ok_and(|id| id.to_string() == part)
}

fn hash_component(part: &str) -> bool {
    part.len() == 64 && part.bytes().all(|c| c.is_ascii_hexdigit())
}

fn known_key(key: &str) -> bool {
    let parts: Vec<_> = key.split('/').collect();
    let revision = |value: &str| {
        value
            .parse::<i64>()
            .is_ok_and(|rev| rev > 0 && rev.to_string() == value)
    };
    match parts.as_slice() {
        ["tracks", track, rev, "original"] => uuid_component(track) && revision(rev),
        ["tracks", track, rev, "original", job] => {
            uuid_component(track) && revision(rev) && uuid_component(job)
        }
        ["tracks", track, rev, "high" | "low", hash] => {
            uuid_component(track) && revision(rev) && hash_component(hash)
        }
        ["artworks", art, "original" | "256"] => uuid_component(art),
        _ => false,
    }
}

async fn readonly(path: &Path) -> Result<SqliteConnection, AppError> {
    Ok(SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(Duration::from_secs(5)),
    )
    .await?)
}

async fn inventory(db: &mut SqliteConnection) -> Result<Vec<Object>, AppError> {
    let missing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tracks t WHERE t.deleted=0 AND NOT EXISTS(SELECT 1 FROM media_revisions m WHERE m.track_id=t.id AND m.revision=t.revision AND m.quality='original'))"
    ).fetch_one(&mut *db).await?;
    if missing {
        return Err(invalid_backup());
    }
    let mut objects: Vec<Object> = sqlx::query_as(
        "SELECT m.object_key AS key,m.byte_length AS bytes,m.sha256 FROM media_revisions m JOIN tracks t ON t.id=m.track_id AND t.revision=m.revision WHERE t.deleted=0 AND m.quality='original'"
    ).fetch_all(&mut *db).await?;
    let artwork: Vec<(String, i64, String, i64, String)> = sqlx::query_as(
        "WITH used(id) AS (SELECT DISTINCT json_extract(data_json,'$.artwork_id') FROM tracks WHERE deleted=0 AND json_extract(data_json,'$.artwork_id') IS NOT NULL) SELECT used.id,a.byte_length,a.sha256,a.thumbnail_length,a.thumbnail_sha256 FROM used LEFT JOIN artworks a ON a.id=used.id"
    ).fetch_all(db).await?;
    for (id, bytes, sha256, thumbnail_bytes, thumbnail_sha) in artwork {
        objects.push(Object {
            key: format!("artworks/{id}/original"),
            bytes,
            sha256,
        });
        objects.push(Object {
            key: format!("artworks/{id}/256"),
            bytes: thumbnail_bytes,
            sha256: thumbnail_sha,
        });
    }
    if objects
        .iter()
        .any(|entry| !known_key(&entry.key) || entry.bytes <= 0 || !hash_component(&entry.sha256))
    {
        return Err(invalid_backup());
    }
    objects.sort_unstable();
    Ok(objects)
}

async fn checksum(
    mut source: impl AsyncRead + Unpin,
    target: Option<PathBuf>,
) -> Result<DigestEntry, AppError> {
    let mut output = if let Some(path) = target {
        let parent = path.parent().ok_or_else(invalid_backup)?;
        tokio::fs::create_dir_all(parent).await?;
        Some(
            tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .await?,
        )
    } else {
        None
    };
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let length = source.read(&mut buffer).await?;
        if length == 0 {
            break;
        }
        size += length as u64;
        digest.update(&buffer[..length]);
        if let Some(file) = &mut output {
            file.write_all(&buffer[..length]).await?;
        }
    }
    if let Some(file) = output {
        file.sync_all().await?;
    }
    Ok(DigestEntry {
        bytes: size,
        sha256: format!("{:x}", digest.finalize()),
    })
}

async fn synced_write(path: &Path, contents: &[u8]) -> Result<(), AppError> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    file.write_all(contents).await?;
    file.sync_all().await?;
    Ok(())
}

async fn file_digest(path: &Path) -> Result<DigestEntry, AppError> {
    checksum(tokio::fs::File::open(path).await?, None).await
}

async fn snapshot(source: &Path, output: &Path) -> Result<(), AppError> {
    let mut source = readonly(source).await?;
    let mut target = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(output)
            .create_if_missing(true),
    )
    .await?;
    {
        let mut from = source.lock_handle().await?;
        let mut to = target.lock_handle().await?;
        // Both handles are locked against SQLx worker access for the entire SQLite backup operation.
        let ok = unsafe {
            use libsqlite3_sys::*;
            let backup = sqlite3_backup_init(
                to.as_raw_handle().as_ptr(),
                c"main".as_ptr(),
                from.as_raw_handle().as_ptr(),
                c"main".as_ptr(),
            );
            if backup.is_null() {
                false
            } else {
                let result = sqlite3_backup_step(backup, -1);
                let finished = sqlite3_backup_finish(backup);
                result == SQLITE_DONE && finished == SQLITE_OK
            }
        };
        if !ok {
            return Err(AppError::internal("SQLite backup failed"));
        }
    }
    sqlx::query("PRAGMA journal_mode=DELETE")
        .execute(&mut target)
        .await?;
    target.close().await?;
    sync_file(output).await?;
    Ok(())
}

#[cfg(windows)]
fn private_dir(dir: &Path) -> Result<(), AppError> {
    let identity = std::process::Command::new("whoami.exe")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()?;
    let output = String::from_utf8_lossy(&identity.stdout);
    let sid = output.split('"').find(|field| {
        field.starts_with("S-1-")
            && field[4..]
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-')
    });
    let sid = sid
        .filter(|_| identity.status.success())
        .ok_or_else(|| AppError::internal("Cannot identify the Windows backup owner"))?;
    let status = std::process::Command::new("icacls.exe")
        .arg(dir)
        .args(["/inheritance:r", "/grant:r", &format!("*{sid}:(OI)(CI)F")])
        .output()?
        .status;
    if !status.success() {
        return Err(AppError::internal("Cannot restrict backup permissions"));
    }
    Ok(())
}

#[cfg(unix)]
fn private_dir(dir: &Path) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn configuration(config: &Config) -> serde_json::Value {
    serde_json::json!({
        "DAGAZ_LISTEN": config.listen.to_string(),
        "DAGAZ_DATA_DIR": config.data_dir,
        "DAGAZ_S3_ENDPOINT": config.s3_endpoint,
        "DAGAZ_S3_BUCKET": config.s3_bucket,
        "DAGAZ_S3_ACCESS_KEY": config.s3_access_key,
        "DAGAZ_S3_SECRET_KEY": config.s3_secret_key,
        "DAGAZ_FFMPEG": config.ffmpeg_path,
        "DAGAZ_FFPROBE": config.ffprobe_path,
        "DAGAZ_MAX_UPLOAD_BYTES": config.max_upload_bytes,
        "DAGAZ_MIN_FREE_BYTES": config.min_free_bytes,
        "DAGAZ_MEDIA_TIMEOUT_SECONDS": config.media_timeout.as_secs(),
    })
}

pub async fn backup(config: &Config, output: &Path) -> Result<(), AppError> {
    if output.symlink_metadata().is_ok() {
        return Err(AppError::invalid("Backup output already exists"));
    }
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = tempfile::Builder::new()
        .prefix(".dagaz-backup-")
        .tempdir_in(parent)?;
    private_dir(temp.path())?;
    let _publication = exclusive(config).await?;
    let snapshot_path = temp.path().join(DB);
    snapshot(&config.data_dir.join(DB), &snapshot_path).await?;
    let mut db = readonly(&snapshot_path).await?;
    let objects = inventory(&mut db).await?;
    db.close().await?;
    let s3 = create_s3(config)?;
    for object in &objects {
        let response = s3
            .get_object()
            .bucket(&config.s3_bucket)
            .key(&object.key)
            .send()
            .await
            .map_err(|_| storage())?;
        if response.content_length() != Some(object.bytes) {
            return Err(invalid_backup());
        }
        let digest = checksum(
            response.body.into_async_read(),
            Some(temp.path().join("objects").join(&object.key)),
        )
        .await?;
        if digest.bytes != object.bytes as u64 || digest.sha256 != object.sha256 {
            return Err(invalid_backup());
        }
    }
    let config_file = temp.path().join(CONFIG);
    synced_write(
        &config_file,
        &serde_json::to_vec_pretty(&configuration(config))?,
    )
    .await?;
    let manifest = Manifest {
        version: 1,
        database: file_digest(&snapshot_path).await?,
        config: file_digest(&config_file).await?,
        objects,
    };
    synced_write(
        &temp.path().join(MANIFEST),
        &serde_json::to_vec_pretty(&manifest)?,
    )
    .await?;
    #[cfg(target_os = "linux")]
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        temp.path(),
        rustix::fs::CWD,
        output,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(std::io::Error::from)?;
    #[cfg(not(target_os = "linux"))]
    std::fs::rename(temp.path(), output)?;
    sync_dir(parent)?;
    Ok(())
}

fn sync_dir(path: &Path) -> Result<(), AppError> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

async fn sync_file(path: &Path) -> Result<(), AppError> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await?
        .sync_all()
        .await?;
    Ok(())
}

fn checked_file(root: &Path, name: &Path) -> Result<PathBuf, AppError> {
    let mut path = root.to_path_buf();
    for component in name.components() {
        let std::path::Component::Normal(part) = component else {
            return Err(invalid_backup());
        };
        path.push(part);
        let meta = path.symlink_metadata()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Err(invalid_backup());
            }
        }
        if meta.is_symlink() {
            return Err(invalid_backup());
        }
    }
    if !path.is_file() {
        return Err(invalid_backup());
    }
    Ok(path)
}

async fn validated_backup(input: &Path) -> Result<(Manifest, String), AppError> {
    let manifest_path = checked_file(input, Path::new(MANIFEST))?;
    if manifest_path.metadata()?.len() > 128 * 1024 * 1024 {
        return Err(invalid_backup());
    }
    let content = tokio::fs::read(manifest_path).await?;
    let manifest: Manifest = serde_json::from_slice(&content).map_err(|_| invalid_backup())?;
    let database = checked_file(input, Path::new(DB))?;
    if manifest.version != 1
        || file_digest(&database).await? != manifest.database
        || file_digest(&checked_file(input, Path::new(CONFIG))?).await? != manifest.config
    {
        return Err(invalid_backup());
    }
    let mut db = readonly(&database).await?;
    if sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_one(&mut db)
        .await?
        != "ok"
        || inventory(&mut db).await? != manifest.objects
    {
        return Err(invalid_backup());
    }
    for object in &manifest.objects {
        let path = checked_file(input, &Path::new("objects").join(&object.key))?;
        let digest = file_digest(&path).await?;
        if digest.bytes != object.bytes as u64 || digest.sha256 != object.sha256 {
            return Err(invalid_backup());
        }
    }
    Ok((manifest, format!("{:x}", Sha256::digest(&content))))
}

async fn reset_restored(db: &SqlitePool) -> Result<(), AppError> {
    let mut tx = db.begin().await?;
    sqlx::raw_sql(
        "DELETE FROM download_manifests;
         DELETE FROM quality_jobs;
         DELETE FROM jobs WHERE kind='transcode';
         DELETE FROM media_revisions WHERE quality<>'original' OR NOT EXISTS(
             SELECT 1 FROM tracks t WHERE t.id=track_id AND t.revision=media_revisions.revision AND t.deleted=0
         );
         UPDATE media_revisions SET superseded_at=NULL;
         DELETE FROM artworks WHERE NOT EXISTS(
             SELECT 1 FROM tracks WHERE deleted=0 AND json_extract(data_json,'$.artwork_id')=artworks.id
         );
         UPDATE tracks SET data_json=json_set(data_json,'$.ready_qualities',json('[\"original\"]'));
         UPDATE uploads SET status='expired' WHERE status='uploading';
         UPDATE uploads SET status='failed' WHERE status='processing';
         UPDATE jobs SET status='failed',errors_json=json_array(json_object(
             'code','restore_interrupted','message','Job input was not included in the backup',
             'request_id',id,'job_id',id)) WHERE status IN ('queued','running');
         UPDATE jobs SET s3_upload_id=NULL;
         DELETE FROM pairing_codes;
         DELETE FROM idempotency WHERE route IN ('playback','manifest');
         UPDATE playback SET state_json=json_set(state_json,
             '$.epoch',json_extract(state_json,'$.epoch')+1,
             '$.paused',json('true'),'$.owner_device_id',NULL,'$.last_report_sequence',0),handoff_json=NULL;
         UPDATE server_meta SET value=CAST(MAX(CAST(value AS INTEGER),(SELECT COALESCE(MAX(sequence),0) FROM changes)) AS TEXT)
             WHERE key='sync_floor';
         DELETE FROM changes;"
    ).execute(&mut *tx).await?;
    sqlx::query("UPDATE server_meta SET value=? WHERE key='generation'")
        .bind(Uuid::new_v4().to_string())
        .execute(&mut *tx)
        .await?;
    let tracks: Vec<(String, i64)> =
        sqlx::query_as("SELECT id,revision FROM tracks WHERE deleted=0")
            .fetch_all(&mut *tx)
            .await?;
    for (track, revision) in tracks {
        crate::qualities::enqueue(
            &mut tx,
            track.parse().map_err(|_| invalid_backup())?,
            revision,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn restore(config: &Config, input: &Path) -> Result<(), AppError> {
    let _instance = server_lock(config)?;
    let _publication = exclusive(config).await?;
    let marker = config.data_dir.join(RESTORE_MARKER);
    for entry in std::fs::read_dir(&config.data_dir)? {
        let entry = entry?;
        if ![INSTANCE_LOCK, PUBLICATION_LOCK, RESTORE_MARKER]
            .iter()
            .any(|name| entry.file_name() == *name)
        {
            return Err(AppError::invalid(
                "Restore requires an empty data directory",
            ));
        }
    }
    let (manifest, fingerprint) = validated_backup(input).await?;
    let expected = serde_json::to_vec(&serde_json::json!({
        "manifest_sha256":fingerprint,"endpoint":config.s3_endpoint,"bucket":config.s3_bucket,
    }))?;
    let resume = marker.is_file();
    let s3 = create_s3(config)?;
    if resume {
        if tokio::fs::read(&marker).await? != expected {
            return Err(invalid_backup());
        }
        let mut token = None;
        loop {
            let page = s3
                .list_objects_v2()
                .bucket(&config.s3_bucket)
                .set_continuation_token(token)
                .send()
                .await
                .map_err(|_| storage())?;
            for entry in page.contents() {
                let key = entry.key().ok_or_else(invalid_backup)?;
                let index = manifest
                    .objects
                    .binary_search_by(|object| object.key.as_str().cmp(key))
                    .map_err(|_| {
                        AppError::invalid("Restore bucket contains an unexpected object")
                    })?;
                let object = &manifest.objects[index];
                let saved = s3
                    .get_object()
                    .bucket(&config.s3_bucket)
                    .key(key)
                    .send()
                    .await
                    .map_err(|_| storage())?;
                let digest = checksum(saved.body.into_async_read(), None).await?;
                if digest.bytes != object.bytes as u64 || digest.sha256 != object.sha256 {
                    return Err(invalid_backup());
                }
            }
            token = page.next_continuation_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
    } else {
        let page = s3
            .list_objects_v2()
            .bucket(&config.s3_bucket)
            .max_keys(1)
            .send()
            .await
            .map_err(|_| storage())?;
        let multipart = s3
            .list_multipart_uploads()
            .bucket(&config.s3_bucket)
            .max_uploads(1)
            .send()
            .await
            .map_err(|_| storage())?;
        if !page.contents().is_empty() || !multipart.uploads().is_empty() {
            return Err(AppError::invalid("Restore requires an empty object bucket"));
        }
        synced_write(&marker, &expected).await?;
        sync_dir(&config.data_dir)?;
    }
    let parent = config
        .data_dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let work = tempfile::Builder::new()
        .prefix(".dagaz-restore-")
        .tempdir_in(parent)?;
    private_dir(work.path())?;
    let mut staged = config.clone();
    staged.data_dir = work.path().into();
    let database = staged.data_dir.join(DB);
    let digest = checksum(
        tokio::fs::File::open(input.join(DB)).await?,
        Some(database.clone()),
    )
    .await?;
    if digest != manifest.database {
        return Err(invalid_backup());
    }
    let db = open_database(&staged).await?;
    reset_restored(&db).await?;
    let state = crate::open_state(staged, db.clone(), s3).await?;
    let staging_job = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO jobs(id,kind,status) VALUES(?,'restore','running')")
        .bind(&staging_job)
        .execute(&db)
        .await?;
    for object in &manifest.objects {
        let file = checked_file(input, &Path::new("objects").join(&object.key))?;
        let verified_copy = work.path().join("restore-object");
        let copied = checksum(
            tokio::fs::File::open(&file).await?,
            Some(verified_copy.clone()),
        )
        .await?;
        if copied.bytes != object.bytes as u64 || copied.sha256 != object.sha256 {
            return Err(invalid_backup());
        }
        let etag = crate::jobs::publish_object(
            &state,
            &staging_job,
            object.bytes,
            &object.sha256,
            &verified_copy,
            &object.key,
        )
        .await?;
        tokio::fs::remove_file(verified_copy).await?;
        sqlx::query("UPDATE jobs SET s3_upload_id=NULL WHERE id=?")
            .bind(&staging_job)
            .execute(&db)
            .await?;
        sqlx::query("UPDATE media_revisions SET storage_etag=? WHERE object_key=?")
            .bind(etag)
            .bind(&object.key)
            .execute(&db)
            .await?;
    }
    sqlx::query("DELETE FROM jobs WHERE id=?")
        .bind(&staging_job)
        .execute(&db)
        .await?;
    drop(state);
    db.close().await;
    let mut db =
        SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&database)).await?;
    sqlx::query("PRAGMA journal_mode=DELETE")
        .execute(&mut db)
        .await?;
    db.close().await?;
    let ready = tempfile::Builder::new()
        .prefix(".dagaz-restore-db-")
        .tempfile_in(&config.data_dir)?;
    let mut source = tokio::fs::File::open(database).await?;
    let mut destination = tokio::fs::File::from_std(ready.reopen()?);
    tokio::io::copy(&mut source, &mut destination).await?;
    destination.sync_all().await?;
    drop(destination);
    ready
        .persist_noclobber(config.data_dir.join(DB))
        .map_err(|error| error.error)?;
    sync_dir(&config.data_dir)?;
    tokio::fs::remove_file(marker).await?;
    sync_dir(&config.data_dir)?;
    Ok(())
}
