use crate::{
    ClientError, ServerConnection,
    connection::{check_status, response},
    library::upload_key,
};
use dagaz_protocol::{
    ArtworkCreated, Job, JobStatus, MetadataBatch, MetadataPatch, Patch, Playlist, PlaylistCreate,
    PlaylistRename, PlaylistTracks, RevisionRequest, TrackRevision,
};
use reqwest::{Method, RequestBuilder, StatusCode};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub fn edited_text(input: &str, original: &str) -> Patch<String> {
    if input == original {
        Patch::Missing
    } else if input.trim().is_empty() {
        Patch::Clear
    } else {
        Patch::Set(input.trim().into())
    }
}

pub fn collect_upload_files(paths: &[PathBuf]) -> Vec<Result<PathBuf, (PathBuf, std::io::Error)>> {
    let mut pending = paths.to_vec();
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    while let Some(path) = pending.pop() {
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                files.push(Err((path, error)));
                continue;
            }
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                continue;
            }
        }
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            match std::fs::read_dir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => pending.push(entry.path()),
                            Err(error) => files.push(Err((path.clone(), error))),
                        }
                    }
                }
                Err(error) => files.push(Err((path, error))),
            }
        } else if metadata.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ["wav", "mp3", "flac"]
                        .iter()
                        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
                })
        {
            match path.canonicalize() {
                Ok(canonical) if seen.insert(canonical.clone()) => files.push(Ok(canonical)),
                Ok(_) => {}
                Err(error) => files.push(Err((path, error))),
            }
        }
    }
    files.sort_by(|a, b| {
        let path = |value: &Result<PathBuf, (PathBuf, std::io::Error)>| match value {
            Ok(path) => path.clone(),
            Err((path, _)) => path.clone(),
        };
        path(a).cmp(&path(b))
    });
    files
}

impl ServerConnection {
    fn edit_request(&self, method: Method, path: &str) -> Result<RequestBuilder, ClientError> {
        self.request(
            method,
            self.base_url()
                .join(path)
                .map_err(|_| ClientError::InvalidResponse)?,
        )
    }

    pub async fn upload_artwork(&self, path: &Path) -> Result<Uuid, ClientError> {
        let mut bytes = Vec::new();
        tokio::fs::File::open(path)
            .await
            .map_err(|_| ClientError::Storage)?
            .take(10 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| ClientError::Storage)?;
        let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            "image/jpeg"
        } else {
            return Err(ClientError::InvalidArtwork);
        };
        if bytes.len() > 10 * 1024 * 1024 {
            return Err(ClientError::InvalidArtwork);
        }
        let reply = self
            .edit_request(Method::POST, "api/v1/artworks")?
            .header("Content-Type", mime)
            .body(bytes)
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        if matches!(reply.status().as_u16(), 413 | 415 | 422) {
            return Err(ClientError::InvalidArtwork);
        }
        Ok(response::<ArtworkCreated>(reply, StatusCode::CREATED)
            .await?
            .id)
    }

    pub async fn cover_thumbnail(&self, id: Uuid) -> Result<Vec<u8>, ClientError> {
        let mut reply = self
            .edit_request(Method::GET, &format!("api/v1/artworks/{id}?size=256"))?
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        check_status(reply.status(), StatusCode::OK)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = reply
            .chunk()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?
        {
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err(ClientError::InvalidArtwork);
            }
            bytes.extend_from_slice(&chunk);
        }
        if !valid_thumbnail(&bytes) {
            return Err(ClientError::InvalidArtwork);
        }
        Ok(bytes)
    }

    pub async fn edit_metadata(
        &self,
        items: Vec<TrackRevision>,
        patch: MetadataPatch,
        operation: Uuid,
    ) -> Result<Job, ClientError> {
        if items.is_empty() || items.len() > 100 || patch == MetadataPatch::default() {
            return Err(ClientError::InvalidInput);
        }
        let reply = self
            .edit_request(Method::POST, "api/v1/tracks/metadata-batch")?
            .header("Idempotency-Key", operation.to_string())
            .json(&MetadataBatch { items, patch })
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        let job: Job = response(reply, StatusCode::ACCEPTED).await?;
        self.wait_for_job(job).await
    }

    pub(crate) async fn wait_for_job(&self, mut job: Job) -> Result<Job, ClientError> {
        let path = format!("api/v1/jobs/{}", job.id);
        while matches!(job.status, JobStatus::Queued | JobStatus::Running) {
            tokio::time::sleep(std::time::Duration::from_millis(750)).await;
            let reply = self
                .edit_request(Method::GET, &path)?
                .send()
                .await
                .map_err(|_| ClientError::ServerUnavailable)?;
            job = response(reply, StatusCode::OK).await?;
        }
        Ok(job)
    }

    pub async fn create_playlist(&self, name: String, key: Uuid) -> Result<Playlist, ClientError> {
        let reply = self
            .edit_request(Method::POST, "api/v1/playlists")?
            .header("Idempotency-Key", key.to_string())
            .json(&PlaylistCreate { name })
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        let playlist: Playlist = response(reply, StatusCode::CREATED).await?;
        if playlist.revision != 1 || playlist.total_count != 0 {
            return Err(ClientError::Conflict);
        }
        Ok(playlist)
    }

    pub async fn playlist(&self, id: Uuid) -> Result<Playlist, ClientError> {
        let path = format!("api/v1/playlists/{id}");
        let reply = self
            .edit_request(Method::GET, &path)?
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        let mut list: Playlist = response(reply, StatusCode::OK).await?;
        let mut cursors = HashSet::new();
        while let Some(cursor) = list.next_cursor.take() {
            if !cursors.insert(cursor.clone()) {
                return Err(ClientError::InvalidResponse);
            }
            let page: Playlist = self
                .catalog(&format!("playlists/{id}"), &[("cursor", &cursor)])
                .await?;
            if page.id != id || page.revision != list.revision {
                return Err(ClientError::Conflict);
            }
            list.track_ids.extend(page.track_ids);
            list.next_cursor = page.next_cursor;
        }
        if list.id != id || list.track_ids.len() as i64 != list.total_count {
            return Err(ClientError::InvalidResponse);
        }
        Ok(list)
    }

    pub async fn playlist_tracks(
        &self,
        id: Uuid,
    ) -> Result<(Playlist, Vec<dagaz_protocol::Track>), ClientError> {
        let playlist = self.playlist(id).await?;
        let mut tracks = std::collections::BTreeMap::new();
        for id in &playlist.track_ids {
            if let std::collections::btree_map::Entry::Vacant(entry) = tracks.entry(*id) {
                entry.insert(self.track(*id).await?);
            }
        }
        let ordered = playlist
            .track_ids
            .iter()
            .map(|id| tracks[id].clone())
            .collect();
        Ok((playlist, ordered))
    }

    pub async fn rename_playlist(
        &self,
        playlist: &Playlist,
        name: String,
        key: Uuid,
    ) -> Result<Playlist, ClientError> {
        let reply = self
            .edit_request(Method::PATCH, &format!("api/v1/playlists/{}", playlist.id))?
            .header("Idempotency-Key", key.to_string())
            .json(&PlaylistRename {
                name,
                expected_revision: playlist.revision,
            })
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        playlist_reply(reply, playlist).await
    }

    pub async fn replace_playlist(
        &self,
        playlist: &Playlist,
        tracks: Vec<Uuid>,
        key: Uuid,
    ) -> Result<Playlist, ClientError> {
        let reply = self
            .edit_request(
                Method::PUT,
                &format!("api/v1/playlists/{}/tracks", playlist.id),
            )?
            .header("Idempotency-Key", key.to_string())
            .json(&PlaylistTracks {
                track_ids: tracks,
                expected_revision: playlist.revision,
            })
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        playlist_reply(reply, playlist).await
    }

    pub async fn delete_playlist(&self, playlist: &Playlist, key: Uuid) -> Result<(), ClientError> {
        let reply = self
            .edit_request(Method::DELETE, &format!("api/v1/playlists/{}", playlist.id))?
            .header("Idempotency-Key", key.to_string())
            .json(&RevisionRequest {
                expected_revision: playlist.revision,
            })
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        check_status(reply.status(), StatusCode::NO_CONTENT)
    }

    pub async fn delete_track(
        &self,
        track: &dagaz_protocol::Track,
        key: Uuid,
    ) -> Result<(), ClientError> {
        let reply = self
            .edit_request(Method::DELETE, &format!("api/v1/tracks/{}", track.id))?
            .header("Idempotency-Key", key.to_string())
            .json(&RevisionRequest {
                expected_revision: track.revision,
            })
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        check_status(reply.status(), StatusCode::NO_CONTENT)
    }
}

pub(crate) fn valid_thumbnail(bytes: &[u8]) -> bool {
    bytes.len() <= 1024 * 1024
        && bytes.get(..24).is_some_and(|header| {
            header.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")
                && header[16..24]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|value| (1..=256).contains(&u32::from_be_bytes(*value)))
        })
}

async fn playlist_reply(
    reply: reqwest::Response,
    original: &Playlist,
) -> Result<Playlist, ClientError> {
    let result: Playlist = response(reply, StatusCode::OK).await?;
    if result.id != original.id || Some(result.revision) != original.revision.checked_add(1) {
        return Err(ClientError::Conflict);
    }
    Ok(result)
}

pub fn edit_operation(draft: Uuid, payload: impl serde::Serialize) -> Uuid {
    let value = serde_json::to_string(&payload).expect("editor requests are serializable");
    Uuid::parse_str(&upload_key(&format!("{draft}:{value}"))).expect("generated UUID")
}
