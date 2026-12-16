use crate::{ClientError, ServerConnection, connection::bounded_response};
use dagaz_protocol::{Device, Page, PlaybackAck, PlaybackCommand, PlaybackReport, PlaybackState};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpStream, sync::mpsc};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_PLAYBACK_MESSAGE: usize = 20 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Reconcile {
    Apply,
    Keep,
    Stop,
    PublishLocal,
    Ignore,
}

pub struct PlaybackController {
    device: Uuid,
    state: Option<PlaybackState>,
    online: bool,
    dirty: bool,
    publishing: bool,
    sequence: i64,
    started: Option<(i64, Uuid)>,
}

impl PlaybackController {
    pub fn new(device: Uuid) -> Self {
        Self {
            device,
            state: None,
            online: false,
            dirty: false,
            publishing: false,
            sequence: 0,
            started: None,
        }
    }

    pub fn state(&self) -> Option<&PlaybackState> {
        self.state.as_ref()
    }
    pub fn online(&self) -> bool {
        self.online
    }
    pub fn disconnect(&mut self) {
        self.online = false;
        if self.publishing {
            self.dirty = true;
            self.publishing = false;
        }
    }
    pub fn mark_offline_change(&mut self) {
        self.dirty = true;
    }
    pub fn finish_publish(&mut self) {
        self.publishing = false;
    }

    pub fn reconcile(&mut self, current: PlaybackState) -> Reconcile {
        let unchanged = self.state.as_ref().is_some_and(|old| {
            old.epoch == current.epoch && old.owner_device_id == current.owner_device_id
        });
        if self.online
            && self.state.as_ref().is_some_and(|old| {
                old.epoch > current.epoch
                    || (unchanged && old.last_report_sequence > current.last_report_sequence)
            })
        {
            return Reconcile::Ignore;
        }
        let owner = current.owner_device_id == Some(self.device);
        let publish = owner && unchanged && self.dirty && !self.online;
        self.sequence = if unchanged {
            self.sequence.max(current.last_report_sequence)
        } else {
            current.last_report_sequence
        };
        if !unchanged {
            self.started = None;
        }
        self.online = true;
        self.dirty = false;
        self.publishing = publish || (owner && self.publishing);
        self.state = Some(current);
        if publish {
            Reconcile::PublishLocal
        } else if !owner {
            Reconcile::Stop
        } else if unchanged {
            Reconcile::Keep
        } else {
            Reconcile::Apply
        }
    }

    pub fn accept_start(&mut self, operation: Uuid, state: &PlaybackState) -> bool {
        if !self.online
            || state.owner_device_id != Some(self.device)
            || self.state.as_ref().is_none_or(|old| {
                old.epoch != state.epoch || old.owner_device_id != state.owner_device_id
            })
            || state.track_id.is_none()
            || self.started.is_some_and(|(epoch, _)| epoch == state.epoch)
        {
            return false;
        }
        self.started = Some((state.epoch, operation));
        self.state = Some(state.clone());
        self.sequence = state.last_report_sequence;
        true
    }

    pub fn report(&mut self, position_ms: i64, paused: bool) -> Option<PlaybackReport> {
        let state = self.state.as_ref()?;
        if !self.online || self.publishing || state.owner_device_id != Some(self.device) {
            return None;
        }
        let track_id = state.track_id?;
        let queue_index = state.queue_index?;
        self.sequence = self.sequence.checked_add(1)?;
        Some(PlaybackReport {
            epoch: state.epoch,
            sequence: self.sequence,
            track_id,
            queue_index,
            position_ms,
            paused,
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlaybackEvent {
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
        code: String,
        state: PlaybackState,
    },
    DevicePresence {
        device_id: Uuid,
        online: bool,
    },
    DeviceRevoked,
    CatalogChanged,
    #[serde(other)]
    Other,
}

pub enum PlaybackMessage {
    Event(PlaybackEvent),
    Disconnected,
    Revoked,
}

impl ServerConnection {
    pub async fn playback_state(&self) -> Result<PlaybackState, ClientError> {
        let url = self
            .base_url()
            .join("api/v1/playback")
            .map_err(|_| ClientError::InvalidResponse)?;
        let reply = self
            .request(Method::GET, url)?
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        bounded_response(reply, StatusCode::OK, MAX_PLAYBACK_MESSAGE).await
    }

    async fn playback_post(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> Result<PlaybackState, ClientError> {
        let url = self
            .base_url()
            .join(path)
            .map_err(|_| ClientError::InvalidResponse)?;
        let reply = self
            .request(Method::POST, url)?
            .json(body)
            .send()
            .await
            .map_err(|_| ClientError::ServerUnavailable)?;
        bounded_response(reply, StatusCode::OK, MAX_PLAYBACK_MESSAGE).await
    }

    pub async fn playback_command(
        &self,
        command: &PlaybackCommand,
    ) -> Result<PlaybackState, ClientError> {
        self.playback_post("api/v1/playback/commands", command)
            .await
    }

    pub async fn retry_playback_command(
        &self,
        command: &PlaybackCommand,
    ) -> Result<PlaybackState, ClientError> {
        match self.playback_command(command).await {
            Err(ClientError::ServerUnavailable) => self.playback_command(command).await,
            result => result,
        }
    }
    pub async fn playback_report(
        &self,
        report: &PlaybackReport,
    ) -> Result<PlaybackState, ClientError> {
        self.playback_post("api/v1/playback/reports", report).await
    }
    pub async fn playback_ack(&self, ack: &PlaybackAck) -> Result<PlaybackState, ClientError> {
        self.playback_post("api/v1/playback/acks", ack).await
    }

    pub async fn playback_devices(&self) -> Result<Vec<Device>, ClientError> {
        let mut devices = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let filters = cursor.as_deref().map(|value| [("cursor", value)]);
            let page: Page<Device> = self
                .catalog(
                    "devices",
                    filters.as_ref().map_or(&[], |value| value.as_slice()),
                )
                .await?;
            devices.extend(page.items);
            let Some(next) = page.next_cursor else {
                return Ok(devices);
            };
            if !seen.insert(next.clone()) {
                return Err(ClientError::InvalidResponse);
            }
            cursor = Some(next);
        }
    }

    async fn connect_playback(
        &self,
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, ClientError> {
        let mut url = self
            .base_url()
            .join("api/v1/events")
            .map_err(|_| ClientError::InvalidResponse)?;
        let request = self
            .request(Method::GET, url.clone())?
            .build()
            .map_err(|_| ClientError::InvalidResponse)?;
        let auth = request
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .ok_or(ClientError::InvalidResponse)?;
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|_| ClientError::InvalidResponse)?;
        let mut ws = url
            .as_str()
            .into_client_request()
            .map_err(|_| ClientError::InvalidResponse)?;
        ws.headers_mut()
            .insert(reqwest::header::AUTHORIZATION, auth.clone());
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_PLAYBACK_MESSAGE))
            .max_frame_size(Some(MAX_PLAYBACK_MESSAGE));
        match tokio::time::timeout(
            Duration::from_secs(8),
            connect_async_with_config(ws, Some(config), true),
        )
        .await
        {
            Ok(Ok((socket, _))) => Ok(socket),
            Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response)))
                if matches!(response.status().as_u16(), 401 | 403) =>
            {
                Err(ClientError::PairingRequired)
            }
            _ => Err(ClientError::ServerUnavailable),
        }
    }

    pub async fn playback_events(
        self: Arc<Self>,
        send: mpsc::Sender<PlaybackMessage>,
        cancel: CancellationToken,
    ) {
        let mut delay = 1u64;
        loop {
            let connection = tokio::select! {
                _ = cancel.cancelled() => return,
                result = self.connect_playback() => result,
            };
            match connection {
                Ok(mut socket) => {
                    let mut reconciled = false;
                    loop {
                        let frame = tokio::select! {
                            _ = cancel.cancelled() => return,
                            frame = tokio::time::timeout(Duration::from_secs(40), socket.next()) => frame,
                        };
                        let Ok(Some(Ok(frame))) = frame else {
                            break;
                        };
                        match frame {
                            Message::Text(text) => {
                                let Ok(event) = serde_json::from_str::<PlaybackEvent>(&text) else {
                                    break;
                                };
                                if !reconciled
                                    && !matches!(event, PlaybackEvent::PlaybackState { .. })
                                {
                                    break;
                                }
                                reconciled = true;
                                delay = 1;
                                let revoked = matches!(event, PlaybackEvent::DeviceRevoked);
                                if send.send(PlaybackMessage::Event(event)).await.is_err()
                                    || revoked
                                {
                                    return;
                                }
                            }
                            Message::Ping(_) => {
                                if !matches!(
                                    tokio::time::timeout(Duration::from_secs(3), socket.flush())
                                        .await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                }
                Err(ClientError::PairingRequired) => {
                    let _ = send.send(PlaybackMessage::Revoked).await;
                    return;
                }
                Err(_) => {}
            }
            if send.send(PlaybackMessage::Disconnected).await.is_err() {
                return;
            }
            let jitter = u64::from(Uuid::new_v4().as_bytes()[0]) * delay;
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay*900+jitter)) => {}
            }
            delay = (delay * 2).min(30);
        }
    }
}
