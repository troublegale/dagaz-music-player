use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::Request,
    http::Method,
    middleware::Next,
};
use dagaz_protocol::{AckPhase, PlaybackAck, PlaybackAction, PlaybackCommand, PlaybackState};
use dagaz_windows::ServerConnection;
use futures_util::{StreamExt, stream};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Default)]
pub(super) struct HandoffReplay {
    transfers: Arc<Mutex<Vec<Bytes>>>,
    accepted: Arc<Mutex<Option<PlaybackState>>>,
    starts: Arc<Mutex<Vec<Uuid>>>,
}

impl HandoffReplay {
    pub(super) fn wrap(&self, app: Router) -> Router {
        let probe = self.clone();
        app.layer(axum::middleware::from_fn(
            move |request: Request, next: Next| {
                let probe = probe.clone();
                async move {
                    let path = request.uri().path();
                    let ack = path == "/api/v1/playback/acks";
                    if request.method() != Method::POST
                        || (!ack && path != "/api/v1/playback/commands")
                    {
                        return next.run(request).await;
                    }
                    let (parts, body) = request.into_parts();
                    let body = to_bytes(body, 64 * 1024).await.unwrap();
                    if ack {
                        let event: PlaybackAck = serde_json::from_slice(&body).unwrap();
                        if matches!(event.phase, AckPhase::Started) {
                            probe.starts.lock().unwrap().push(event.operation_id);
                        }
                        return next.run(Request::from_parts(parts, Body::from(body))).await;
                    }
                    let cmd: PlaybackCommand = serde_json::from_slice(&body).unwrap();
                    let interrupt = if matches!(cmd.action, PlaybackAction::Transfer { .. }) {
                        let mut transfers = probe.transfers.lock().unwrap();
                        transfers.push(body.clone());
                        transfers.len() == 1
                    } else {
                        false
                    };
                    let response = next.run(Request::from_parts(parts, Body::from(body))).await;
                    if !interrupt || !response.status().is_success() {
                        return response;
                    }
                    let (parts, body) = response.into_parts();
                    let body = to_bytes(body, 64 * 1024).await.unwrap();
                    *probe.accepted.lock().unwrap() = Some(serde_json::from_slice(&body).unwrap());
                    // Send a prefix so the client sees an interrupted body after the server commits.
                    let prefix = stream::once(async move { Ok(body.slice(..1)) });
                    let interrupted = stream::once(async {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        Err(std::io::Error::other(
                            "fixture interrupted the transfer response",
                        ))
                    });
                    axum::response::Response::from_parts(
                        parts,
                        Body::from_stream(prefix.chain(interrupted)),
                    )
                }
            },
        ))
    }

    pub(super) async fn transfer(
        &self,
        windows: &ServerConnection,
        command: &PlaybackCommand,
    ) -> Result<(), dagaz_windows::ClientError> {
        let replayed = windows.retry_playback_command(command).await?;
        assert_eq!(self.accepted.lock().unwrap().as_ref(), Some(&replayed));
        let transfers = self.transfers.lock().unwrap();
        assert_eq!(transfers.len(), 2);
        assert_eq!(transfers[0], transfers[1]);
        println!(
            "Windows retried the same transfer after an interrupted HTTP body and received the original receipt"
        );
        Ok(())
    }

    pub(super) fn assert_started_once(&self, operation: Uuid) {
        let starts = self.starts.lock().unwrap();
        assert_eq!(starts.iter().filter(|&&id| id == operation).count(), 1);
    }
}
