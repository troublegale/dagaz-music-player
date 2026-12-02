use crate::{AppState, auth::Identity, playback};
use axum::{
    Extension,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::IntoResponse,
};
use dagaz_protocol::PlaybackState;
use serde::Serialize;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Event {
    PlaybackState {
        state: PlaybackState,
    },
    Prepare {
        operation_id: Uuid,
        epoch: i64,
        state: PlaybackState,
    },
    Stop {
        operation_id: Uuid,
        epoch: i64,
    },
    Start {
        operation_id: Uuid,
        epoch: i64,
        state: PlaybackState,
    },
    TransferFailed {
        operation_id: Uuid,
        code: &'static str,
        state: PlaybackState,
    },
    DeviceRevoked,
    DevicePresence {
        device_id: Uuid,
        online: bool,
    },
    CatalogChanged,
    JobChanged {
        job_id: Uuid,
    },
}

type Session = (Uuid, oneshot::Sender<bool>);

pub(crate) struct Events {
    publish: broadcast::Sender<(Option<Uuid>, Arc<Event>)>,
    clients: Mutex<HashMap<Uuid, Session>>,
    pub(crate) shutdown: CancellationToken,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            publish: broadcast::channel(64).0,
            clients: Mutex::default(),
            shutdown: CancellationToken::new(),
        }
    }
}

impl Events {
    pub(crate) fn send(&self, device: Option<Uuid>, event: Event) {
        let _ = self.publish.send((device, Arc::new(event)));
    }

    pub(crate) async fn online(&self, device: Uuid) -> bool {
        self.clients.lock().await.contains_key(&device)
    }

    pub(crate) async fn revoke(&self, device: Uuid) {
        if let Some((_, close)) = self.clients.lock().await.remove(&device) {
            let _ = close.send(true);
            self.send(
                None,
                Event::DevicePresence {
                    device_id: device,
                    online: false,
                },
            );
        }
    }
}

pub(crate) async fn upgrade(
    State(state): State<Arc<AppState>>,
    Extension(Identity(device)): Extension<Identity>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| serve(socket, state, device))
}

const SEND_TIMEOUT: Duration = Duration::from_secs(3);

async fn send(socket: &mut WebSocket, event: &Event) -> bool {
    let Ok(payload) = serde_json::to_string(event) else {
        return false;
    };
    matches!(
        tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(payload.into()))).await,
        Ok(Ok(()))
    )
}

async fn serve(mut socket: WebSocket, state: Arc<AppState>, device: Uuid) {
    let (close, mut closing) = oneshot::channel();
    let session = Uuid::new_v4();
    let (mut events, current, phase) = {
        let _guard = state.playback_lock.lock().await;
        if state.events.shutdown.is_cancelled()
            || !matches!(playback::is_authorized(&state.db, device).await, Ok(true))
        {
            return;
        }
        let Ok((current, phase)) = playback::reconnect(&state.db, device).await else {
            return;
        };
        let events = state.events.publish.subscribe();
        let previous = state
            .events
            .clients
            .lock()
            .await
            .insert(device, (session, close));
        if let Some((_, old)) = previous {
            let _ = old.send(false);
        } else {
            state.events.send(
                None,
                Event::DevicePresence {
                    device_id: device,
                    online: true,
                },
            );
        }
        (events, current, phase)
    };
    if send(&mut socket, &Event::PlaybackState { state: current }).await {
        if let Some(phase) = phase {
            send(&mut socket, &phase).await;
        }
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        let mut last_seen = tokio::time::Instant::now();
        loop {
            tokio::select! {
                biased;
                _ = state.events.shutdown.cancelled() => break,
                closing = &mut closing => {
                    if closing == Ok(true) {
                        send(&mut socket, &Event::DeviceRevoked).await;
                    }
                    break;
                }
                message = socket.recv() => {
                    match message {
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => last_seen = tokio::time::Instant::now(),
                        _ => break,
                    }
                }
                event = events.recv() => {
                    let Ok((recipient, event)) = event else { break; };
                    if recipient.is_none_or(|id| id == device) && !send(&mut socket, &event).await {
                        break;
                    }
                }
                _ = heartbeat.tick() => {
                    if last_seen.elapsed() >= Duration::from_secs(45)
                        || !matches!(tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Ping(Default::default()))).await, Ok(Ok(())))
                    {
                        break;
                    }
                }
            }
        }
    }
    let mut clients = state.events.clients.lock().await;
    if clients
        .get(&device)
        .is_some_and(|(current, _)| *current == session)
    {
        clients.remove(&device);
        state.events.send(
            None,
            Event::DevicePresence {
                device_id: device,
                online: false,
            },
        );
    }
    drop(clients);
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Close(None))).await;
}

pub(crate) fn job_changed(state: &AppState, id: &str) {
    if let Ok(job_id) = id.parse() {
        state.events.send(None, Event::JobChanged { job_id });
    }
}
