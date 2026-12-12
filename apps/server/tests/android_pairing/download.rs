use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, stream};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

pub const PREFIX_BYTES: usize = 256 * 1024;
const NO_REQUEST: u64 = u64::MAX;

pub struct DownloadProbe {
    track_path: String,
    resume_file: PathBuf,
    interrupted: AtomicBool,
    resumed_from: AtomicU64,
}

impl DownloadProbe {
    pub fn new(track: uuid::Uuid, resume_file: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            track_path: format!("/api/v1/tracks/{track}/media"),
            resume_file,
            interrupted: AtomicBool::new(false),
            resumed_from: AtomicU64::new(NO_REQUEST),
        })
    }

    pub fn wrap(self: &Arc<Self>, app: Router) -> Router {
        app.layer(middleware::from_fn_with_state(self.clone(), interrupt))
    }

    pub fn assert_resumed(&self) {
        let offset = self.resumed_from.load(Ordering::Relaxed);
        assert_eq!(offset, PREFIX_BYTES as u64, "First resumed media request");
        println!("Playlist download resumed with HTTP Range at byte {offset}");
    }
}

async fn interrupt(
    State(probe): State<Arc<DownloadProbe>>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() != Method::GET || request.uri().path() != probe.track_path {
        return next.run(request).await;
    }
    if probe.resume_file.is_file() {
        let offset = request
            .headers()
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("bytes="))
            .and_then(|value| value.split_once('-'))
            .and_then(|(offset, _)| offset.parse().ok())
            .unwrap_or(0);
        let _ = probe.resumed_from.compare_exchange(
            NO_REQUEST,
            offset,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        return next.run(request).await;
    }
    if probe.interrupted.swap(true, Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let response = next.run(request).await;
    if !response.status().is_success() {
        return response;
    }
    let (parts, body) = response.into_parts();
    let prefix = stream::unfold(
        Some((body.into_data_stream(), PREFIX_BYTES)),
        |state| async move {
            let (mut body, remaining) = state?;
            if remaining == 0 {
                // Give the socket time to deliver the prefix before ending the response.
                tokio::time::sleep(Duration::from_millis(250)).await;
                return Some((
                    Err(std::io::Error::other(
                        "fixture media connection interrupted",
                    )),
                    None,
                ));
            }
            match body.next().await? {
                Ok(bytes) => {
                    let count = bytes.len().min(remaining);
                    Some((Ok(bytes.slice(..count)), Some((body, remaining - count))))
                }
                Err(error) => Some((Err(std::io::Error::other(error)), None)),
            }
        },
    );
    Response::from_parts(parts, Body::from_stream(prefix))
}
