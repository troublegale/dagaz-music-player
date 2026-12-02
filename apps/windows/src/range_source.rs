use crate::{ClientError, ServerConnection, connection::check_status};
use dagaz_protocol::MediaDescriptor;
use reqwest::{Method, StatusCode};
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{runtime::Handle, task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub const RANGE_BYTES: usize = 512 * 1024;

pub struct RangeReader {
    cache: Option<crate::downloads::OfflineStore>,
    connection: Arc<ServerConnection>,
    media: MediaDescriptor,
    runtime: Handle,
    cancel: CancellationToken,
    waiting: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    position: u64,
    window: (u64, Vec<u8>),
    pending: Option<(u64, JoinHandle<io::Result<Vec<u8>>>)>,
}

impl RangeReader {
    #[cfg(feature = "ui")]
    pub(crate) fn set_cache(&mut self, cache: crate::downloads::OfflineStore) {
        self.cache = Some(cache);
    }
    #[cfg(feature = "ui")]
    pub(crate) fn prime(&mut self, bytes: Vec<u8>) {
        let next = bytes.len() as u64;
        self.window = (0, bytes);
        if next < self.media.byte_length as u64 {
            self.fetch(next);
        }
    }

    pub fn new(
        connection: Arc<ServerConnection>,
        media: MediaDescriptor,
        runtime: Handle,
        cancel: CancellationToken,
        waiting: Arc<AtomicBool>,
        failed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            cache: None,
            connection,
            media,
            runtime,
            cancel,
            waiting,
            failed,
            position: 0,
            window: (0, Vec::new()),
            pending: None,
        }
    }

    fn fetch(&mut self, offset: u64) {
        if let Some((_, previous)) = self.pending.take() {
            previous.abort();
        }
        let connection = self.connection.clone();
        let media = self.media.clone();
        let cancel = self.cancel.clone();
        let cache = self.cache.clone();
        self.pending = Some((offset, self.runtime.spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => Err(io::Error::other("Playback cancelled")),
                result = async {
                    if let Some(cache) = &cache && let Some(bytes) = cache.cached_range(&media, offset).await { return Ok(bytes); }
                    let bytes = retry_network(|| connection.audio_range(&media, offset, RANGE_BYTES)).await.map_err(io::Error::other)?;
                    if let Some(cache) = &cache { cache.cache_range(&media, offset, &bytes).await; }
                    Ok(bytes)
                } => result
            }
        })));
    }
}

pub(crate) async fn retry_network<T, F, Fut>(mut request: F) -> Result<T, ClientError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ClientError>>,
{
    let delays = [1, 2, 4, 8, 16, 30];
    let mut attempt = 0usize;
    loop {
        match request().await {
            Err(
                ClientError::ServerUnavailable | ClientError::Preparing | ClientError::RateLimited,
            ) => {
                let millis = delays[attempt] * 1000;
                let jitter = u64::from(uuid::Uuid::new_v4().as_bytes()[0]) * millis / 1280;
                tokio::time::sleep(Duration::from_millis(millis * 9 / 10 + jitter)).await;
                attempt = (attempt + 1).min(delays.len() - 1);
            }
            result => return result,
        }
    }
}

impl Read for RangeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let length = self.media.byte_length.max(0) as u64;
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("Playback cancelled"));
        }
        if out.is_empty() || self.position >= length {
            return Ok(0);
        }
        let offset = self.position / RANGE_BYTES as u64 * RANGE_BYTES as u64;
        if self.window.1.is_empty() || self.window.0 != offset {
            if self
                .pending
                .as_ref()
                .is_none_or(|(pending, _)| *pending != offset)
            {
                self.fetch(offset);
            }
            let (_, pending) = self.pending.take().expect("range task was started");
            self.waiting
                .store(!pending.is_finished(), Ordering::Relaxed);
            let bytes = self
                .runtime
                .block_on(pending)
                .map_err(io::Error::other)
                .and_then(|result| result);
            self.waiting.store(false, Ordering::Relaxed);
            if bytes.is_err() && !self.cancel.is_cancelled() {
                self.failed.store(true, Ordering::Relaxed);
            }
            self.window = (offset, bytes?);
            let next = offset + self.window.1.len() as u64;
            if next < length {
                self.fetch(next);
            }
        }
        let bytes = &self.window.1[(self.position - offset) as usize..];
        let count = bytes.len().min(out.len());
        out[..count].copy_from_slice(&bytes[..count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for RangeReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => {
                (self.media.byte_length.max(0) as u64).checked_add_signed(offset)
            }
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid audio offset"))?;
        self.position = target;
        let block = target / RANGE_BYTES as u64 * RANGE_BYTES as u64;
        if target < self.media.byte_length.max(0) as u64
            && block != self.window.0
            && self
                .pending
                .as_ref()
                .is_none_or(|(offset, _)| *offset != block)
        {
            self.fetch(block);
        }
        Ok(target)
    }
}

impl Drop for RangeReader {
    fn drop(&mut self) {
        if let Some((_, task)) = self.pending.take() {
            task.abort();
        }
    }
}

impl ServerConnection {
    pub async fn audio_range(
        &self,
        media: &MediaDescriptor,
        start: u64,
        count: usize,
    ) -> Result<Vec<u8>, ClientError> {
        let url = self.media_url(media.track_id, media.revision, media.effective_quality)?;
        let length = u64::try_from(media.byte_length).map_err(|_| ClientError::InvalidResponse)?;
        if url.as_str() != media.url || start >= length || count == 0 || count > RANGE_BYTES {
            return Err(ClientError::InvalidResponse);
        }
        let count = (length - start).min(count as u64);
        let end = start + count - 1;
        let mut response = self
            .request(Method::GET, url)?
            .header("If-Match", &media.etag)
            .header("Accept-Encoding", "identity")
            .header("Range", format!("bytes={start}-{end}"))
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        check_status(response.status(), StatusCode::PARTIAL_CONTENT)?;
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        let range = format!("bytes {start}-{end}/{length}");
        if header("Content-Range") != Some(range.as_str())
            || header("ETag") != Some(media.etag.as_str())
            || !header("X-Content-SHA256")
                .is_some_and(|value| value.eq_ignore_ascii_case(&media.sha256))
            || header("Content-Encoding").is_some_and(|value| value != "identity")
            || response.content_length() != Some(count)
        {
            return Err(ClientError::InvalidResponse);
        }
        let mut bytes = Vec::with_capacity(count as usize);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?
        {
            if chunk.len() > count as usize - bytes.len() {
                return Err(ClientError::InvalidResponse);
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != count as usize {
            return Err(ClientError::ServerUnavailable);
        }
        Ok(bytes)
    }
}
