use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode},
    middleware::Next,
    response::IntoResponse,
};
use dagaz_protocol::{
    AckPhase, Platform, PlaybackAck, PlaybackAction, PlaybackCommand, QueueUpdate, Repeat,
};
use dagaz_windows::ServerConnection;
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Clone, Default)]
pub(super) struct HandoffFailure {
    first: Arc<Mutex<Option<Uuid>>>,
    pub(super) windows_link: Arc<OnceLock<watch::Sender<bool>>>,
}

impl HandoffFailure {
    pub(super) fn wrap(&self, app: Router) -> Router {
        let fault = self.clone();
        app.layer(axum::middleware::from_fn(
            move |request: Request, next: Next| {
                let fault = fault.clone();
                async move {
                    if request.method() != Method::POST
                        || request.uri().path() != "/api/v1/playback/acks"
                    {
                        return next.run(request).await;
                    }
                    let (parts, body) = request.into_parts();
                    let body = to_bytes(body, 4096).await.unwrap();
                    let ack: PlaybackAck = serde_json::from_slice(&body).unwrap();
                    if matches!(ack.phase, AckPhase::Ready) {
                        let first = *fault.first.lock().unwrap().get_or_insert(ack.operation_id);
                        if first == ack.operation_id {
                            return StatusCode::CONFLICT.into_response();
                        }
                        fault.windows_link.get().unwrap().send(false).unwrap();
                        // The proxy closes the source socket before the server processes Ready.
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    next.run(Request::from_parts(parts, Body::from(body))).await
                }
            },
        ))
    }
}

pub(super) async fn start_source(
    windows: &ServerConnection,
    track: Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let devices = windows.playback_devices().await?;
            if devices
                .iter()
                .any(|d| d.online && d.id == windows.device_id())
                && devices
                    .iter()
                    .any(|d| d.online && matches!(d.platform, Platform::Android))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        windows
            .playback_command(&PlaybackCommand {
                operation_id: Uuid::new_v4(),
                expected_epoch: windows.playback_state().await?.epoch,
                action: PlaybackAction::PlayHere(QueueUpdate {
                    queue: vec![track],
                    play_order: vec![0],
                    queue_index: Some(0),
                    position_ms: 1000,
                    repeat: Repeat::All,
                    shuffle_seed: None,
                }),
            })
            .await
    })
    .await??;
    Ok(())
}
