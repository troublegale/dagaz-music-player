use crate::{
    ClientError, ServerConnection,
    connection::response,
    library::quality_name,
    range_source::{RANGE_BYTES, retry_network},
};
use dagaz_protocol::{
    ManifestCreate, ManifestCreated, ManifestPage, MediaDescriptor, Quality, Track,
};
use reqwest::{Method, StatusCode};
use sha2::{Digest, Sha256};
use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub struct OfflineStore {
    pub(crate) db: SqlitePool,
    pub(crate) dir: PathBuf,
    pub(crate) sync_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    stream_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    selection_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone, Debug)]
pub struct LocalMedia {
    pub revision: i64,
    pub quality: Quality,
    pub path: PathBuf,
    pub sha256: String,
    pub byte_length: i64,
}

#[derive(Clone)]
pub struct OfflineTrack {
    pub track: Track,
    pub media: LocalMedia,
    pub deleted: bool,
    pub detached: bool,
}

pub struct Selection {
    pub id: Uuid,
    pub label: String,
    pub request: Option<ManifestCreate>,
}

#[derive(Clone, Copy, PartialEq, sqlx::Type)]
#[repr(i32)]
pub enum DownloadMode {
    Save = 0,
    Refresh = 1,
    ReplaceQuality = 2,
}

pub type PendingDownload = (Uuid, String, ManifestCreate, DownloadMode);

fn storage(_: impl std::fmt::Display) -> ClientError {
    ClientError::Storage
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(data: &str) -> Result<T, ClientError> {
    serde_json::from_str(data).map_err(|_| ClientError::InvalidResponse)
}

pub fn resolve_download(existing: Option<Quality>, requested: Quality, force: bool) -> bool {
    let rank = |quality| match quality {
        Quality::Original => 3,
        Quality::High => 2,
        Quality::Low => 1,
    };
    existing.is_some_and(|quality| {
        if force {
            quality == requested
        } else {
            rank(quality) >= rank(requested)
        }
    })
}

impl OfflineStore {
    pub async fn open(profile: &Path, origin: &str) -> Result<Self, ClientError> {
        let scope = format!("{:x}", Sha256::digest(origin.as_bytes()));
        let dir = profile.join("offline").join(scope);
        tokio::fs::create_dir_all(&dir).await.map_err(storage)?;
        let options = SqliteConnectOptions::new()
            .filename(dir.join("library.db"))
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal);
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(storage)?;
        sqlx::migrate!("./migrations")
            .run(&db)
            .await
            .map_err(storage)?;
        let store = Self {
            db,
            dir,
            sync_lock: Default::default(),
            stream_lock: Default::default(),
            selection_lock: Default::default(),
        };
        store.cleanup().await;
        Ok(store)
    }

    fn name(media: &MediaDescriptor, extension: &str) -> Result<String, ClientError> {
        if media.revision <= 0
            || media.byte_length <= 0
            || media.sha256.len() != 64
            || !media.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(ClientError::InvalidResponse);
        }
        Ok(format!(
            "{}-{}-{}-{}.{}",
            media.track_id,
            media.revision,
            quality_name(media.effective_quality),
            media.sha256.to_ascii_lowercase(),
            extension
        ))
    }
    pub fn partial_path(&self, media: &MediaDescriptor) -> Result<PathBuf, ClientError> {
        Ok(self.dir.join(Self::name(media, "part")?))
    }

    fn media_row(&self, row: &sqlx::sqlite::SqliteRow) -> Result<LocalMedia, ClientError> {
        let name: String = row.try_get("name").map_err(storage)?;
        if !valid_file_name(&name) {
            return Err(ClientError::Storage);
        }
        let quality: String = row.try_get("quality").map_err(storage)?;
        Ok(LocalMedia {
            revision: row.try_get("media_revision").map_err(storage)?,
            quality: decode(&format!("\"{quality}\""))?,
            path: self.dir.join(name),
            sha256: row.try_get("sha").map_err(storage)?,
            byte_length: row.try_get("bytes").map_err(storage)?,
        })
    }

    pub async fn ready(&self, id: Uuid) -> Result<Option<LocalMedia>, ClientError> {
        let row = sqlx::query("SELECT revision AS media_revision,quality,sha,bytes,name FROM local_media WHERE track=?")
            .bind(id.to_string()).fetch_optional(&self.db).await.map_err(storage)?;
        Ok(row
            .as_ref()
            .map(|row| self.media_row(row))
            .transpose()?
            .filter(|media| {
                std::fs::metadata(&media.path)
                    .is_ok_and(|file| file.is_file() && file.len() == media.byte_length as u64)
            }))
    }

    pub async fn record_track(&self, track: &Track, deleted: bool) -> Result<(), ClientError> {
        let value = serde_json::to_string(track).map_err(storage)?;
        sqlx::query("INSERT INTO catalog(kind,id,revision,payload,search,deleted) VALUES('track',?,?,?,?,?) ON CONFLICT(kind,id,slot) DO UPDATE SET revision=excluded.revision,payload=excluded.payload,search=excluded.search,deleted=excluded.deleted WHERE excluded.revision>=catalog.revision")
            .bind(track.id.to_string()).bind(track.revision).bind(value).bind(search_text(track)).bind(deleted)
            .execute(&self.db).await.map_err(storage)?;
        Ok(())
    }

    pub async fn publish(&self, media: &MediaDescriptor) -> Result<(), ClientError> {
        let part = self.partial_path(media)?;
        let mut file = tokio::fs::File::open(&part).await.map_err(storage)?;
        let mut digest = Sha256::new();
        let mut input = vec![0; 128 * 1024];
        let mut length = 0u64;
        loop {
            let count = file.read(&mut input).await.map_err(storage)?;
            if count == 0 {
                break;
            }
            length += count as u64;
            if length > media.byte_length as u64 {
                break;
            }
            digest.update(&input[..count]);
        }
        drop(file);
        if length != media.byte_length as u64
            || !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(&media.sha256)
        {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(ClientError::InvalidResponse);
        }
        let name = Self::name(media, "audio")?;
        let id = media.track_id.to_string();
        let mut transaction = self.db.begin().await.map_err(storage)?;
        let dead: Option<bool> = sqlx::query_scalar(
            "SELECT deleted FROM catalog WHERE kind='track' AND id=? AND slot='live'",
        )
        .bind(&id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(storage)?;
        if dead != Some(false) {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(ClientError::MediaGone);
        }
        let final_path = self.dir.join(&name);
        tokio::fs::rename(&part, &final_path)
            .await
            .map_err(storage)?;
        sqlx::query(
            "INSERT OR IGNORE INTO garbage SELECT name FROM local_media WHERE track=? AND name<>?",
        )
        .bind(&id)
        .bind(&name)
        .execute(&mut *transaction)
        .await
        .map_err(storage)?;
        sqlx::query("INSERT INTO local_media VALUES(?,?,?,?,?,?) ON CONFLICT(track) DO UPDATE SET revision=excluded.revision,quality=excluded.quality,sha=excluded.sha,bytes=excluded.bytes,name=excluded.name")
            .bind(&id).bind(media.revision).bind(quality_name(media.effective_quality)).bind(&media.sha256)
            .bind(media.byte_length).bind(&name).execute(&mut *transaction).await.map_err(storage)?;
        sqlx::query("DELETE FROM garbage WHERE name=?")
            .bind(name)
            .execute(&mut *transaction)
            .await
            .map_err(storage)?;
        transaction.commit().await.map_err(storage)?;
        self.clear_stream(media).await;
        self.cleanup().await;
        Ok(())
    }

    async fn cleanup(&self) {
        let Ok(names) = sqlx::query_scalar::<_, String>("SELECT name FROM garbage")
            .fetch_all(&self.db)
            .await
        else {
            return;
        };
        for name in names {
            if !valid_file_name(&name) {
                continue;
            }
            let Ok(mut tx) = self.db.begin_with("BEGIN IMMEDIATE").await else {
                continue;
            };
            if !matches!(
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM garbage WHERE name=?) AND NOT EXISTS(SELECT 1 FROM local_media WHERE name=?)"
                ).bind(&name).bind(&name).fetch_one(&mut *tx).await,
                Ok(true)
            ) {
                continue;
            }
            if let Err(error) = tokio::fs::remove_file(self.dir.join(&name)).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                continue;
            }
            if sqlx::query("DELETE FROM garbage WHERE name=?")
                .bind(name)
                .execute(&mut *tx)
                .await
                .is_ok()
            {
                let _ = tx.commit().await;
            }
        }
    }

    pub async fn search(&self, text: &str) -> Result<Vec<OfflineTrack>, ClientError> {
        let rows = sqlx::query("SELECT c.payload,c.deleted,m.revision AS media_revision,m.quality,m.sha,m.bytes,m.name,NOT EXISTS(SELECT 1 FROM pins WHERE track=m.track) AS detached FROM catalog c JOIN local_media m ON c.id=m.track WHERE c.kind='track' AND c.slot='live' AND instr(c.search,?)>0 ORDER BY c.search,c.id")
            .bind(text.trim().to_lowercase()).fetch_all(&self.db).await.map_err(storage)?;
        let tracks: Vec<OfflineTrack> = rows
            .iter()
            .map(|row| {
                Ok(OfflineTrack {
                    track: decode(row.try_get("payload").map_err(storage)?)?,
                    media: self.media_row(row)?,
                    deleted: row.try_get("deleted").map_err(storage)?,
                    detached: row.try_get("detached").map_err(storage)?,
                })
            })
            .collect::<Result<_, ClientError>>()?;
        Ok(tracks
            .into_iter()
            .filter(|row| {
                std::fs::metadata(&row.media.path)
                    .is_ok_and(|file| file.is_file() && file.len() == row.media.byte_length as u64)
            })
            .collect())
    }

    pub async fn selection_tracks(&self, selection: Uuid) -> Result<Vec<Track>, ClientError> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT c.payload FROM pins p JOIN catalog c ON c.id=p.track JOIN local_media m ON m.track=p.track WHERE p.selection=? AND c.kind='track' AND c.slot='live' ORDER BY p.position")
            .bind(selection.to_string()).fetch_all(&self.db).await.map_err(storage)?;
        rows.iter().map(|row| decode(row)).collect()
    }

    pub async fn selections(&self) -> Result<Vec<Selection>, ClientError> {
        let rows = sqlx::query("SELECT id,label,request FROM selections ORDER BY label,id")
            .fetch_all(&self.db)
            .await
            .map_err(storage)?;
        rows.iter()
            .map(|row| {
                Ok(Selection {
                    id: Uuid::parse_str(row.try_get("id").map_err(storage)?).map_err(storage)?,
                    label: row.try_get("label").map_err(storage)?,
                    request: row
                        .try_get::<Option<&str>, _>("request")
                        .map_err(storage)?
                        .map(decode)
                        .transpose()?,
                })
            })
            .collect()
    }

    pub async fn save_selection(
        &self,
        id: Uuid,
        label: &str,
        members: &[Uuid],
    ) -> Result<(), ClientError> {
        let _lock = self.selection_lock.lock().await;
        self.pin_selection(id, label, members, None).await
    }

    async fn pin_selection(
        &self,
        id: Uuid,
        label: &str,
        members: &[Uuid],
        request: Option<&str>,
    ) -> Result<(), ClientError> {
        let mut tx = self.db.begin().await.map_err(storage)?;
        let id = id.to_string();
        sqlx::query("INSERT INTO selections VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET label=excluded.label,request=excluded.request")
            .bind(&id).bind(label).bind(request).execute(&mut *tx).await.map_err(storage)?;
        sqlx::query("DELETE FROM pins WHERE selection=?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        for (index, member) in members.iter().enumerate() {
            sqlx::query("INSERT INTO pins VALUES(?,?,?)")
                .bind(&id)
                .bind(index as i64)
                .bind(member.to_string())
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
        }
        sqlx::query("DELETE FROM transfers WHERE selection=?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        self.cleanup().await;
        Ok(())
    }

    pub async fn remove_selection(&self, id: Uuid) -> Result<(), ClientError> {
        let _lock = self.selection_lock.lock().await;
        let mut tx = self.db.begin().await.map_err(storage)?;
        let id = id.to_string();
        let members = Self::members(&mut tx, &id).await?;
        sqlx::query("DELETE FROM selections WHERE id=?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        Self::release_unpinned(&mut tx, members).await?;
        tx.commit().await.map_err(storage)?;
        self.cleanup().await;
        Ok(())
    }

    pub async fn remove_detached_track(&self, id: Uuid) -> Result<(), ClientError> {
        let _lock = self.selection_lock.lock().await;
        let mut tx = self.db.begin().await.map_err(storage)?;
        Self::release_unpinned(&mut tx, vec![id.to_string()]).await?;
        tx.commit().await.map_err(storage)?;
        self.cleanup().await;
        Ok(())
    }

    async fn members(
        tx: &mut sqlx::SqliteTransaction<'_>,
        selection: &str,
    ) -> Result<Vec<String>, ClientError> {
        sqlx::query_scalar("SELECT DISTINCT track FROM pins WHERE selection=?")
            .bind(selection)
            .fetch_all(&mut **tx)
            .await
            .map_err(storage)
    }

    async fn release_unpinned(
        tx: &mut sqlx::SqliteTransaction<'_>,
        members: Vec<String>,
    ) -> Result<(), ClientError> {
        for track in members {
            sqlx::query("INSERT OR IGNORE INTO garbage SELECT name FROM local_media WHERE track=? AND NOT EXISTS(SELECT 1 FROM pins WHERE track=?)")
                .bind(&track).bind(&track).execute(&mut **tx).await.map_err(storage)?;
            sqlx::query("DELETE FROM local_media WHERE track=? AND NOT EXISTS(SELECT 1 FROM pins WHERE track=?)")
                .bind(&track).bind(&track).execute(&mut **tx).await.map_err(storage)?;
        }
        Ok(())
    }

    pub async fn pending(&self) -> Result<Option<PendingDownload>, ClientError> {
        let row: Option<(String, String, String, DownloadMode)> = sqlx::query_as(
            "SELECT selection,label,request,mode FROM transfers ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_optional(&self.db)
        .await
        .map_err(storage)?;
        row.map(|(id, label, request, mode)| {
            Ok((
                Uuid::parse_str(&id).map_err(storage)?,
                label,
                decode(&request)?,
                mode,
            ))
        })
        .transpose()
    }

    pub async fn partial_tracks(&self) -> HashSet<Uuid> {
        self.partials()
            .await
            .into_iter()
            .map(|(track, _)| track)
            .collect()
    }

    async fn partials(&self) -> Vec<(Uuid, PathBuf)> {
        let Ok(mut entries) = tokio::fs::read_dir(&self.dir).await else {
            return Vec::new();
        };
        let mut files = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".part")
                && let Some(id) = name.get(..36)
                && let Ok(id) = Uuid::parse_str(id)
            {
                files.push((id, entry.path()));
            }
        }
        files
    }

    pub(crate) async fn remove_deleted_partials(&self) -> Result<(), ClientError> {
        for (track, path) in self.partials().await {
            let deleted: Option<bool> = sqlx::query_scalar(
                "SELECT deleted FROM catalog WHERE kind='track' AND id=? AND slot='live'",
            )
            .bind(track.to_string())
            .fetch_optional(&self.db)
            .await
            .map_err(storage)?;
            if deleted == Some(true) {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
        Ok(())
    }

    pub async fn download(
        &self,
        connection: &ServerConnection,
        selection: Uuid,
        label: &str,
        request: ManifestCreate,
        mode: DownloadMode,
        cancel: CancellationToken,
    ) -> Result<(), ClientError> {
        let _lock = self.selection_lock.lock().await;
        let request_json = serde_json::to_string(&request).map_err(storage)?;
        let selection_key = selection.to_string();
        let (operation, saved): (String, Option<String>) = sqlx::query_as("INSERT INTO transfers VALUES(?,?,NULL,?,?,?) ON CONFLICT(selection) DO UPDATE SET operation=CASE WHEN request=excluded.request THEN operation ELSE excluded.operation END, manifest=CASE WHEN request=excluded.request THEN manifest ELSE NULL END,request=excluded.request,label=excluded.label,mode=excluded.mode RETURNING operation,manifest")
            .bind(&selection_key).bind(Uuid::new_v4().to_string()).bind(&request_json).bind(label).bind(mode).fetch_one(&self.db).await.map_err(storage)?;
        let manifest = if let Some(id) = saved {
            Uuid::parse_str(&id).map_err(storage)?
        } else {
            let url = connection
                .base_url()
                .join("api/v1/download-manifests")
                .map_err(storage)?;
            let result: ManifestCreated = tokio::select! {
                _ = cancel.cancelled() => return Err(ClientError::ServerUnavailable),
                result = retry_network(|| async {
                    let reply = connection.request(Method::POST, url.clone())?
                        .header("Idempotency-Key", &operation).json(&request).send()
                        .await.map_err(|_| ClientError::ServerUnavailable)?;
                    response(reply, StatusCode::CREATED).await
                }) => result?,
            };
            sqlx::query("UPDATE transfers SET manifest=? WHERE selection=?")
                .bind(result.id.to_string())
                .bind(&selection_key)
                .execute(&self.db)
                .await
                .map_err(storage)?;
            result.id
        };
        let mut members = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut cursors = HashSet::new();
        let mut revision = None;
        loop {
            let filters = cursor.as_deref().map(|value| [("cursor", value)]);
            let path = format!("download-manifests/{manifest}");
            let result = tokio::select! {
                _ = cancel.cancelled() => return Err(ClientError::ServerUnavailable),
                result = retry_network(|| connection.catalog(
                    &path, filters.as_slice().first().map_or(&[], |value| value),
                )) => result,
            };
            let page: ManifestPage = match result {
                Err(ClientError::MediaGone) => {
                    sqlx::query("DELETE FROM transfers WHERE selection=?")
                        .bind(&selection_key)
                        .execute(&self.db)
                        .await
                        .map_err(storage)?;
                    return Err(ClientError::MediaGone);
                }
                result => result?,
            };
            if revision.is_some_and(|previous| previous != page.selection_revision) {
                return Err(ClientError::Conflict);
            }
            revision = Some(page.selection_revision);
            for mut media in page.items {
                if cancel.is_cancelled() {
                    return Err(ClientError::ServerUnavailable);
                }
                let id = media.track_id;
                members.push(id);
                if !seen.insert(id) {
                    continue;
                }
                let ready = self.ready(id).await?;
                let current = tokio::select! {
                    _ = cancel.cancelled() => return Err(ClientError::ServerUnavailable),
                    result = retry_network(|| connection.track(id)) => result?,
                };
                self.record_track(&current, false).await?;
                if let Some(artwork) = current.artwork_id {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(ClientError::ServerUnavailable),
                        () = self.save_cover(connection, artwork) => {}
                    }
                }
                if mode == DownloadMode::Save
                    && resolve_download(
                        ready.as_ref().map(|media| media.quality),
                        request.quality,
                        false,
                    )
                {
                    continue;
                }
                if media.requested_quality != request.quality
                    || (media.effective_quality != request.quality
                        && media.effective_quality != Quality::Original)
                {
                    return Err(ClientError::InvalidResponse);
                }
                let canonical =
                    connection.media_url(id, media.revision, media.effective_quality)?;
                if !media.url.starts_with('/')
                    || connection.base_url().join(&media.url).ok().as_ref() != Some(&canonical)
                {
                    return Err(ClientError::InvalidResponse);
                }
                media.url = canonical.into();
                if mode == DownloadMode::Refresh
                    && let Some(existing) = ready.as_ref()
                    && existing.quality != media.effective_quality
                    && resolve_download(Some(existing.quality), media.effective_quality, false)
                {
                    media = tokio::select! {
                        _ = cancel.cancelled() => return Err(ClientError::ServerUnavailable),
                        result = retry_network(|| connection.media(id, media.revision, existing.quality)) => result?,
                    };
                }
                if let Some(existing) = ready.as_ref()
                    && existing.revision == media.revision
                    && existing.quality == media.effective_quality
                    && existing.sha256.eq_ignore_ascii_case(&media.sha256)
                {
                    continue;
                }
                self.fetch(connection, &media, &cancel).await?;
            }
            if page
                .next_cursor
                .as_ref()
                .is_some_and(|next| !cursors.insert(next.clone()))
            {
                return Err(ClientError::InvalidResponse);
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        if cancel.is_cancelled() {
            return Err(ClientError::ServerUnavailable);
        }
        self.pin_selection(selection, label, &members, Some(&request_json))
            .await
    }

    pub async fn cover(&self, id: Uuid) -> Option<Vec<u8>> {
        let file = tokio::fs::File::open(self.dir.join(format!("{id}.png")))
            .await
            .ok()?;
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        crate::editor::valid_thumbnail(&bytes).then_some(bytes)
    }

    pub(crate) async fn save_cover(&self, connection: &ServerConnection, id: Uuid) {
        let path = self.dir.join(format!("{id}.png"));
        if self.cover(id).await.is_none()
            && let Ok(bytes) = connection.cover_thumbnail(id).await
        {
            let _ = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let mut temp =
                    tempfile::NamedTempFile::new_in(path.parent().expect("cover directory"))?;
                std::io::Write::write_all(&mut temp, &bytes)?;
                temp.persist(path)?;
                Ok(())
            })
            .await;
        }
    }

    async fn fetch(
        &self,
        connection: &ServerConnection,
        media: &MediaDescriptor,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        let path = self.partial_path(media)?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(storage)?;
        let mut offset = file.metadata().await.map_err(storage)?.len();
        let length = media.byte_length as u64;
        if offset > length {
            file.set_len(0).await.map_err(storage)?;
            offset = 0;
        }
        while offset < length {
            let block = tokio::select! {
                _ = cancel.cancelled() => return Err(ClientError::ServerUnavailable),
                result = retry_network(|| connection.audio_range(media,offset,RANGE_BYTES)) => result?,
            };
            file.write_all(&block).await.map_err(storage)?;
            offset += block.len() as u64;
        }
        file.sync_all().await.map_err(storage)?;
        drop(file);
        self.publish(media).await
    }

    fn stream_prefix(media: &MediaDescriptor) -> Result<String, ClientError> {
        Self::name(media, "range")
    }

    pub(crate) async fn cached_range(
        &self,
        media: &MediaDescriptor,
        offset: u64,
    ) -> Option<Vec<u8>> {
        let path = self
            .dir
            .join("stream")
            .join(format!("{}-{offset}", Self::stream_prefix(media).ok()?));
        let _lock = self.stream_lock.lock().await;
        let expected =
            (u64::try_from(media.byte_length).ok()?.checked_sub(offset)?).min(RANGE_BYTES as u64);
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .await
            .ok()?;
        if file.metadata().await.ok()?.len() != expected + 32 {
            return None;
        }
        let mut bytes = vec![0; expected as usize + 32];
        file.read_exact(&mut bytes).await.ok()?;
        let (hash, data) = bytes.split_at(32);
        if &Sha256::digest(data)[..] != hash {
            return None;
        }
        let _ = file
            .into_std()
            .await
            .set_modified(std::time::SystemTime::now());
        Some(data.to_vec())
    }

    pub(crate) async fn cache_range(&self, media: &MediaDescriptor, offset: u64, bytes: &[u8]) {
        let Ok(prefix) = Self::stream_prefix(media) else {
            return;
        };
        let _lock = self.stream_lock.lock().await;
        if self
            .ready(media.track_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|local| {
                local.revision == media.revision && local.sha256.eq_ignore_ascii_case(&media.sha256)
            })
        {
            return;
        }
        let dir = self.dir.join("stream");
        if tokio::fs::create_dir_all(&dir).await.is_err() {
            return;
        }
        let path = dir.join(format!("{prefix}-{offset}"));
        let mut payload = Sha256::digest(bytes).to_vec();
        payload.extend_from_slice(bytes);
        if tokio::fs::write(&path, payload).await.is_err() {
            let _ = tokio::fs::remove_file(path).await;
        }
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let mut files = entries
                .flatten()
                .filter_map(|entry| {
                    let info = entry.metadata().ok()?;
                    info.is_file()
                        .then(|| (info.modified().ok(), info.len(), entry.path()))
                })
                .collect::<Vec<_>>();
            let mut total: u64 = files.iter().map(|(_, length, _)| length).sum();
            if total <= 1024 * 1024 * 1024 {
                return;
            }
            files.sort_unstable_by_key(|(time, _, _)| *time);
            for (_, length, path) in files {
                if total <= 1024 * 1024 * 1024 {
                    break;
                }
                if std::fs::remove_file(path).is_ok() {
                    total -= length;
                }
            }
        })
        .await;
    }

    async fn clear_stream(&self, media: &MediaDescriptor) {
        let Ok(prefix) = Self::stream_prefix(media) else {
            return;
        };
        let _lock = self.stream_lock.lock().await;
        let Ok(mut entries) = tokio::fs::read_dir(self.dir.join("stream")).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
}

pub(crate) fn search_text(track: &Track) -> String {
    format!(
        "{} {} {} {}",
        track.title.as_deref().unwrap_or_default(),
        track.filename,
        track.artist.as_deref().unwrap_or_default(),
        track.album.as_deref().unwrap_or_default()
    )
    .to_lowercase()
}

fn valid_file_name(name: &str) -> bool {
    name.ends_with(".audio")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
}
