use crate::{
    ClientError, ServerConnection,
    connection::{check_status, response},
};
use dagaz_protocol::{
    Album, Artist, Job, JobStatus, MediaDescriptor, Page, Playlist, Quality, Track, UploadCreate,
    UploadState, UploadStatus,
};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use url::Url;
use uuid::Uuid;

#[derive(Clone)]
pub struct UploadDraft {
    path: std::path::PathBuf,
    id: Uuid,
    create: UploadCreate,
}

impl UploadDraft {
    pub async fn open(path: std::path::PathBuf) -> Result<Self, ClientError> {
        use sha2::{Digest, Sha256};
        use tokio::io::AsyncReadExt;
        let filename = path
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or(ClientError::InvalidInput)?
            .to_owned();
        if !path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "wav" | "mp3" | "flac"))
        {
            return Err(ClientError::InvalidInput);
        }
        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|_| ClientError::Storage)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; 128 * 1024];
        let mut total_bytes = 0i64;
        loop {
            let read = file
                .read(&mut buffer)
                .await
                .map_err(|_| ClientError::Storage)?;
            if read == 0 {
                break;
            }
            total_bytes = total_bytes
                .checked_add(read as i64)
                .ok_or(ClientError::InvalidInput)?;
            hasher.update(&buffer[..read]);
        }
        if total_bytes == 0 {
            return Err(ClientError::InvalidInput);
        }
        Ok(Self {
            path,
            id: Uuid::new_v4(),
            create: UploadCreate {
                filename,
                total_bytes,
                sha256: format!("{:x}", hasher.finalize()),
            },
        })
    }
    pub fn filename(&self) -> &str {
        &self.create.filename
    }
    pub async fn send(&self, connection: &ServerConnection) -> Result<Job, ClientError> {
        use sha2::{Digest, Sha256};
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut file = tokio::fs::File::open(&self.path)
            .await
            .map_err(|_| ClientError::Storage)?;
        let current = Self::open(self.path.clone()).await?;
        if current.create.sha256 != self.create.sha256 {
            return Err(ClientError::InvalidInput);
        }
        let api = |path: &str| {
            connection
                .base_url()
                .join(path)
                .map_err(|_| ClientError::InvalidResponse)
        };
        let mut upload: UploadState = response(
            connection
                .request(Method::POST, api("api/v1/uploads")?)?
                .header("Idempotency-Key", self.id.to_string())
                .json(&self.create)
                .send()
                .await
                .map_err(|_| ClientError::ServerUnavailable)?,
            StatusCode::CREATED,
        )
        .await?;
        if upload.total_bytes != self.create.total_bytes || upload.offset > upload.total_bytes {
            return Err(ClientError::InvalidResponse);
        }
        if matches!(upload.status, UploadStatus::Expired) {
            return Err(ClientError::MediaGone);
        }
        let id = upload.id;
        let path = format!("api/v1/uploads/{id}");
        file.seek(std::io::SeekFrom::Start(upload.offset as u64))
            .await
            .map_err(|_| ClientError::Storage)?;
        while upload.offset < upload.total_bytes {
            let offset = upload.offset;
            let count = (upload.total_bytes - offset).min(1024 * 1024) as usize;
            let mut bytes = vec![0; count];
            file.read_exact(&mut bytes)
                .await
                .map_err(|_| ClientError::Storage)?;
            let key = format!("{}:{offset}", self.id);
            let hash = format!("{:x}", Sha256::digest(&bytes));
            upload = response(
                connection
                    .request(Method::PATCH, api(&path)?)?
                    .header("Idempotency-Key", upload_key(&key))
                    .header("Content-Type", "application/octet-stream")
                    .header("Upload-Offset", offset.to_string())
                    .header("X-Chunk-SHA256", hash)
                    .body(bytes)
                    .send()
                    .await
                    .map_err(|_| ClientError::ServerUnavailable)?,
                StatusCode::OK,
            )
            .await?;
            if upload.id != id
                || upload.total_bytes != self.create.total_bytes
                || upload.offset != offset + count as i64
            {
                return Err(ClientError::InvalidResponse);
            }
        }
        let mut job: Job = response(
            connection
                .request(Method::POST, api(&format!("{path}/complete"))?)?
                .header(
                    "Idempotency-Key",
                    upload_key(&format!("{}:complete", self.id)),
                )
                .send()
                .await
                .map_err(|_| ClientError::ServerUnavailable)?,
            StatusCode::ACCEPTED,
        )
        .await?;
        let job_path = format!("api/v1/jobs/{}", job.id);
        while matches!(job.status, JobStatus::Queued | JobStatus::Running) {
            tokio::time::sleep(std::time::Duration::from_millis(750)).await;
            job = response(
                connection
                    .request(Method::GET, api(&job_path)?)?
                    .send()
                    .await
                    .map_err(|_| ClientError::ServerUnavailable)?,
                StatusCode::OK,
            )
            .await?;
        }
        Ok(job)
    }
}

fn upload_key(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(input.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    Uuid::from_bytes(bytes).to_string()
}

pub(crate) fn quality_name(quality: Quality) -> &'static str {
    match quality {
        Quality::Original => "original",
        Quality::High => "high",
        Quality::Low => "low",
    }
}

impl ServerConnection {
    async fn catalog<T: DeserializeOwned>(
        &self,
        path: &str,
        filters: &[(&str, &str)],
    ) -> Result<T, ClientError> {
        let mut url = self
            .base_url()
            .join(&format!("api/v1/{path}"))
            .map_err(|_| ClientError::InvalidResponse)?;
        url.query_pairs_mut().extend_pairs(filters.iter().copied());
        response(
            self.request(Method::GET, url)?
                .send()
                .await
                .map_err(|_| ClientError::ServerUnavailable)?,
            StatusCode::OK,
        )
        .await
    }

    pub async fn tracks(
        &self,
        query: &str,
        cursor: Option<&str>,
        album: Option<Uuid>,
        artist: Option<Uuid>,
    ) -> Result<Page<Track>, ClientError> {
        let path = album.map_or_else(|| "tracks".to_owned(), |id| format!("albums/{id}/tracks"));
        let artist = artist.map(|id| id.to_string());
        let mut filters = vec![("q", query), ("limit", "100")];
        if let Some(cursor) = cursor {
            filters.push(("cursor", cursor));
        }
        if let Some(artist) = artist.as_deref() {
            filters.push(("artist_id", artist));
        }
        self.catalog(&path, &filters).await
    }

    pub async fn albums(&self, cursor: Option<&str>) -> Result<Page<Album>, ClientError> {
        self.catalog(
            "albums",
            &cursor.map(|value| [("cursor", value)]).as_slice().concat(),
        )
        .await
    }

    pub async fn artists(&self, cursor: Option<&str>) -> Result<Page<Artist>, ClientError> {
        self.catalog(
            "artists",
            &cursor.map(|value| [("cursor", value)]).as_slice().concat(),
        )
        .await
    }

    pub async fn playlists(&self, cursor: Option<&str>) -> Result<Page<Playlist>, ClientError> {
        self.catalog(
            "playlists",
            &cursor.map(|value| [("cursor", value)]).as_slice().concat(),
        )
        .await
    }

    pub async fn track(&self, id: Uuid) -> Result<Track, ClientError> {
        self.catalog(&format!("tracks/{id}"), &[]).await
    }

    pub(crate) fn media_url(
        &self,
        id: Uuid,
        revision: i64,
        quality: Quality,
    ) -> Result<Url, ClientError> {
        if revision <= 0 {
            return Err(ClientError::InvalidResponse);
        }
        self.base_url()
            .join(&format!(
                "api/v1/tracks/{id}/media?revision={revision}&quality={}",
                quality_name(quality)
            ))
            .map_err(|_| ClientError::InvalidResponse)
    }

    pub async fn media(
        &self,
        id: Uuid,
        revision: i64,
        quality: Quality,
    ) -> Result<MediaDescriptor, ClientError> {
        let response = self
            .request(Method::HEAD, self.media_url(id, revision, quality)?)?
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        if response.status() == StatusCode::UNPROCESSABLE_ENTITY {
            return Err(ClientError::QualityFailed);
        }
        check_status(response.status(), StatusCode::OK)?;
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        let effective = match header("X-Effective-Quality") {
            Some("original") => Quality::Original,
            Some(value) if value == quality_name(quality) => quality,
            _ => return Err(ClientError::InvalidResponse),
        };
        let invalid = ClientError::InvalidResponse;
        let byte_length = header("Content-Length")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|&length| length > 0)
            .ok_or(invalid)?;
        let etag = header("ETag")
            .filter(|value| value.len() >= 2 && value.starts_with('"') && value.ends_with('"'))
            .ok_or(ClientError::InvalidResponse)?;
        let sha256 = header("X-Content-SHA256")
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(ClientError::InvalidResponse)?;
        if header("Accept-Ranges") != Some("bytes") {
            return Err(ClientError::InvalidResponse);
        }
        Ok(MediaDescriptor {
            track_id: id,
            revision,
            requested_quality: quality,
            effective_quality: effective,
            byte_length,
            sha256: sha256.to_ascii_lowercase(),
            etag: etag.into(),
            url: self.media_url(id, revision, effective)?.into(),
        })
    }
}
