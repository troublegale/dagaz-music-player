use super::*;
use dagaz_protocol::{
    AckPhase, Device, PlaybackAck, PlaybackAction, PlaybackCommand, PlaybackState, QueueUpdate,
};
use dagaz_windows::playback::{PlaybackController, PlaybackEvent, PlaybackMessage, Reconcile};
use std::{collections::HashMap, time::Instant};
use tokio_util::sync::CancellationToken;

struct AudioPhase {
    operation: Uuid,
    epoch: i64,
    generation: u64,
    start: Option<bool>,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct Coordinated {
    controller: Option<PlaybackController>,
    events: Option<tokio::sync::mpsc::Receiver<PlaybackMessage>>,
    cancel: CancellationToken,
    tracks: HashMap<Uuid, Track>,
    devices: Vec<Device>,
    devices_open: bool,
    command: bool,
    replaying: bool,
    phase: Option<AudioPhase>,
    loading_phase: Option<(Uuid, i64)>,
    prepared: Option<(Uuid, i64)>,
    last_stop: Option<(Uuid, i64, i64)>,
    last_start: Option<(Uuid, i64)>,
    pending_stop: Option<(Uuid, i64)>,
    takeover: Option<QueueUpdate>,
    last_report: Option<Instant>,
    audio_request: u64,
    message: String,
}

impl Drop for Coordinated {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Dagaz {
    pub(in crate::app) fn connect_playback(&mut self) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let session = &mut self.browser.coordinated;
        let (send, receive) = tokio::sync::mpsc::channel(32);
        session.controller = Some(PlaybackController::new(connection.device_id()));
        session.events = Some(receive);
        self.runtime
            .spawn(connection.playback_events(send, session.cancel.clone()));
    }

    fn coordinated_state(&self) -> Option<&PlaybackState> {
        self.browser.coordinated.controller.as_ref()?.state()
    }

    pub(super) fn remote_action(&mut self, action: PlaybackAction, cx: &mut Context<Self>) -> bool {
        self.send_remote_action(action, false, cx)
    }

    fn send_remote_action(
        &mut self,
        action: PlaybackAction,
        confirmed: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let session = &mut self.browser.coordinated;
        let Some(controller) = session.controller.as_mut() else {
            return false;
        };
        if !controller.online() {
            controller.mark_offline_change();
            return false;
        }
        let Some(current) = controller.state() else {
            return false;
        };
        if session.command || session.replaying {
            return true;
        }
        let Some(connection) = self.connection.clone() else {
            return false;
        };
        if let PlaybackAction::PlayHere(queue) = &action
            && !confirmed
            && let Some(owner) = current.owner_device_id
            && owner != connection.device_id()
            && !session
                .devices
                .iter()
                .any(|device| device.id == owner && device.online)
        {
            session.takeover = Some(queue.clone());
            cx.notify();
            return true;
        }
        session.takeover = None;
        let cmd = PlaybackCommand {
            operation_id: Uuid::new_v4(),
            expected_epoch: current.epoch,
            action,
        };
        let transfer = matches!(cmd.action, PlaybackAction::Transfer { .. });
        session.command = true;
        session.message = if transfer {
            "Переносим воспроизведение…".into()
        } else {
            String::new()
        };
        let device = connection.device_id();
        let task = self.runtime.spawn(async move {
            let result = connection.playback_command(&cmd).await;
            if matches!(result, Err(ClientError::ServerUnavailable)) {
                connection.playback_command(&cmd).await
            } else {
                result
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::ServerUnavailable));
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.device_id() != device)
                {
                    return;
                }
                this.browser.coordinated.command = false;
                if let Err(error) = result {
                    this.browser.coordinated.message = error.to_string();
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
        true
    }

    pub(super) fn remember_tracks(&mut self, tracks: &[Track]) {
        for track in tracks {
            self.browser
                .coordinated
                .tracks
                .insert(track.id, track.clone());
        }
    }

    pub(super) fn known_track(&self, id: Uuid) -> Option<Track> {
        self.browser
            .coordinated
            .tracks
            .get(&id)
            .cloned()
            .or_else(|| {
                self.browser
                    .offline
                    .rows
                    .get(&id)
                    .map(|row| row.track.clone())
            })
            .or_else(|| {
                self.browser
                    .tracks
                    .iter()
                    .find(|track| track.id == id)
                    .cloned()
            })
    }

    fn set_remote_queue(&mut self, state: &PlaybackState) {
        self.browser.repeat = state.repeat;
        self.browser.seed = state.shuffle_seed;
        if let Some(queue) = state
            .queue
            .iter()
            .map(|&id| self.known_track(id))
            .collect::<Option<Vec<_>>>()
        {
            self.browser.queue = queue;
            self.browser.order.clone_from(&state.play_order);
            self.browser.index = state
                .queue_index
                .and_then(|index| state.play_order.iter().position(|&i| i == index))
                .unwrap_or(0);
        } else {
            self.browser.queue.clear();
            self.browser.order.clear();
        }
    }

    pub(super) fn transport_state(&self) -> Option<&PlaybackState> {
        self.browser
            .coordinated
            .controller
            .as_ref()
            .filter(|controller| controller.online())?
            .state()
    }

    fn refresh_devices(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let id = connection.device_id();
        let task = self
            .runtime
            .spawn(async move { connection.playback_devices().await });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(devices)) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_some_and(|connection| connection.device_id() == id)
                {
                    this.browser.coordinated.devices = devices;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn acknowledge(
        &self,
        operation_id: Uuid,
        epoch: i64,
        phase: AckPhase,
        position_ms: Option<i64>,
    ) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        self.runtime.spawn(async move {
            let ack = PlaybackAck {
                operation_id,
                epoch,
                phase,
                position_ms,
                error: None,
            };
            if matches!(
                connection.playback_ack(&ack).await,
                Err(ClientError::ServerUnavailable)
            ) {
                let _ = connection.playback_ack(&ack).await;
            }
        });
    }

    fn prepare_remote_audio(
        &mut self,
        state: PlaybackState,
        phase: Option<(Uuid, i64, Option<bool>)>,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = state.track_id else {
            return;
        };
        self.browser.coordinated.audio_request += 1;
        self.browser.coordinated.loading_phase = phase.map(|(id, epoch, _)| (id, epoch));
        let request = self.browser.coordinated.audio_request;
        self.browser.was_playing = false;
        if let Some(track) = self.known_track(id) {
            self.install_remote_audio(track, state, phase);
            return;
        }
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let device = connection.device_id();
        let task = self
            .runtime
            .spawn(async move { connection.track(id).await });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::ServerUnavailable));
            let _ = this.update(cx, |this, cx| {
                if this.browser.coordinated.audio_request != request
                    || this
                        .connection
                        .as_ref()
                        .is_none_or(|value| value.device_id() != device)
                {
                    return;
                }
                match result {
                    Ok(track) => this.install_remote_audio(track, state, phase),
                    Err(error) => {
                        this.browser.coordinated.loading_phase = None;
                        this.browser.coordinated.message = error.to_string();
                        if let Some((id, epoch, _)) = phase {
                            this.acknowledge(id, epoch, AckPhase::Failed, None);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install_remote_audio(
        &mut self,
        track: Track,
        state: PlaybackState,
        phase: Option<(Uuid, i64, Option<bool>)>,
    ) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        self.remember_tracks(std::slice::from_ref(&track));
        if phase.is_none_or(|(_, _, start)| start.is_some()) {
            self.set_remote_queue(&state);
        }
        let position = Duration::from_millis(state.position_ms as u64);
        let paused = phase.is_some() || state.paused;
        let status = self.browser.status.borrow().clone();
        let reuse = phase.is_some_and(|(id, epoch, start)| {
            start.is_some() && self.browser.coordinated.prepared == Some((id, epoch - 1))
        }) && status.track_id == Some(track.id)
            && status.state == AudioState::Paused
            && status.position.abs_diff(position) <= Duration::from_millis(50);
        let generation = if reuse {
            status.generation
        } else if let Some(saved) = self.browser.offline.rows.get(&track.id) {
            self.browser
                .player
                .prepare_local_at(track, saved.media.path.clone(), position, paused)
        } else {
            self.browser.player.prepare_cached_at(
                connection.clone(),
                track,
                self.browser.quality,
                self.browser.offline.store.clone(),
                (position, paused),
            )
        };
        self.browser.coordinated.loading_phase = None;
        self.browser.coordinated.phase = phase.map(|(operation, epoch, start)| AudioPhase {
            operation,
            epoch,
            generation,
            start,
            deadline: Instant::now()
                + Duration::from_millis(if start.is_some() { 2600 } else { 9000 }),
        });
        if phase.is_none() {
            self.prefetch_remote(&state, connection);
        }
    }

    fn prefetch_remote(&self, state: &PlaybackState, connection: Arc<ServerConnection>) {
        let next = state
            .queue_index
            .and_then(|index| state.play_order.iter().position(|&entry| entry == index))
            .and_then(|index| state.play_order.get(index + 1))
            .and_then(|&index| state.queue.get(index))
            .copied();
        if let Some(id) = next
            && !self.browser.offline.rows.contains_key(&id)
            && let Some(track) = self.known_track(id)
        {
            self.browser
                .player
                .prefetch(connection, &track, self.browser.quality);
        }
    }

    fn poll_audio_phase(&mut self) {
        let Some(phase) = self.browser.coordinated.phase.as_ref() else {
            return;
        };
        let status = self.browser.status.borrow().clone();
        let current = status.generation == phase.generation;
        let expired = phase.deadline <= Instant::now();
        let reply = if expired || (current && status.state == AudioState::Failed) {
            self.browser.player.stop();
            AckPhase::Failed
        } else if current && status.state == AudioState::Paused {
            match phase.start {
                None => AckPhase::Ready,
                Some(true) => AckPhase::Started,
                Some(false) => {
                    self.browser.player.play();
                    return;
                }
            }
        } else if current && status.state == AudioState::Playing && phase.start == Some(false) {
            AckPhase::Started
        } else {
            return;
        };
        let phase = self.browser.coordinated.phase.take().unwrap();
        self.browser.coordinated.prepared =
            matches!(reply, AckPhase::Ready).then_some((phase.operation, phase.epoch));
        if matches!(reply, AckPhase::Started) {
            self.browser.coordinated.last_start = Some((phase.operation, phase.epoch));
        }
        self.acknowledge(phase.operation, phase.epoch, reply, None);
    }

    fn apply_remote_state(&mut self, state: PlaybackState, cx: &mut Context<Self>) {
        let previous = self.coordinated_state().map(|old| {
            (
                (old.owner_device_id, old.track_id, old.queue_index),
                old.position_ms,
            )
        });
        let (owner, epoch, repeat, seed) = (
            state.owner_device_id,
            state.epoch,
            state.repeat,
            state.shuffle_seed,
        );
        let Some(controller) = self.browser.coordinated.controller.as_mut() else {
            return;
        };
        let was_online = controller.online();
        let decision = controller.reconcile(state);
        if !was_online {
            self.refresh_devices(cx);
            self.update_local_catalog(cx);
        }
        if self.browser.coordinated.replaying || decision == Reconcile::Ignore {
            return;
        }
        match decision {
            Reconcile::PublishLocal => self.publish_local_queue(epoch, cx),
            Reconcile::Stop => {
                self.browser.repeat = repeat;
                self.browser.seed = seed;
                if previous.is_some_and(|((old, _, _), _)| old != owner) {
                    self.browser.coordinated.message.clear();
                }
                let preparing = self
                    .browser
                    .coordinated
                    .prepared
                    .is_some_and(|(_, pending)| pending == epoch)
                    || self
                        .browser
                        .coordinated
                        .loading_phase
                        .is_some_and(|(_, pending)| pending == epoch)
                    || self
                        .browser
                        .coordinated
                        .phase
                        .as_ref()
                        .is_some_and(|phase| phase.start.is_none() && phase.epoch == epoch);
                if !preparing {
                    self.reset_remote_audio();
                }
            }
            Reconcile::Apply => {
                let Some(state) = self.coordinated_state().cloned() else {
                    return;
                };
                self.browser.coordinated.last_report = None;
                let changed_track = previous.is_none_or(|(old, _)| {
                    old != (state.owner_device_id, state.track_id, state.queue_index)
                });
                self.set_remote_queue(&state);
                let status = self.browser.status.borrow().clone();
                if state.track_id.is_none() {
                    self.reset_remote_audio();
                } else if changed_track
                    || status.track_id != state.track_id
                    || matches!(status.state, AudioState::Stopped | AudioState::Failed)
                {
                    if !state.paused || (!changed_track && status.track_id.is_some()) {
                        self.prepare_remote_audio(state, None, cx);
                    }
                } else {
                    let jumped =
                        previous.is_some_and(|(_, position)| position != state.position_ms);
                    if state.paused {
                        self.browser.player.pause();
                    } else {
                        self.browser.player.play();
                    }
                    if jumped {
                        self.browser
                            .player
                            .seek(Duration::from_millis(state.position_ms as u64));
                    }
                }
            }
            Reconcile::Keep | Reconcile::Ignore => {}
        }
        cx.notify();
    }

    fn reset_remote_audio(&mut self) {
        let session = &mut self.browser.coordinated;
        session.audio_request += 1;
        session.phase = None;
        session.loading_phase = None;
        session.prepared = None;
        self.browser.was_playing = false;
        if self.browser.status.borrow().track_id.is_some() {
            self.browser.player.stop();
        }
    }

    fn publish_local_queue(&mut self, epoch: i64, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let device = connection.device_id();
        let status = self.browser.status.borrow().clone();
        let paused = !self.local_play_requested();
        let queue = self.queue_update(milliseconds(status.position));
        let action = if queue.queue.is_empty() {
            if paused {
                PlaybackAction::Pause
            } else {
                PlaybackAction::Resume
            }
        } else {
            PlaybackAction::ReplaceQueue(queue)
        };
        let request = PlaybackCommand {
            operation_id: Uuid::new_v4(),
            expected_epoch: epoch,
            action,
        };
        self.browser.coordinated.replaying = true;
        let task = self.runtime.spawn(async move {
            let result = async {
                let mut state = connection.playback_command(&request).await?;
                if state.track_id.is_some() && state.paused != paused {
                    let next = PlaybackCommand {
                        operation_id: Uuid::new_v4(),
                        expected_epoch: state.epoch,
                        action: if paused {
                            PlaybackAction::Pause
                        } else {
                            PlaybackAction::Resume
                        },
                    };
                    state = connection.playback_command(&next).await?;
                }
                Ok::<_, ClientError>(state)
            }
            .await;
            match result {
                Ok(state) => (true, Ok(state)),
                Err(_) => (false, connection.playback_state().await),
            }
        });
        cx.spawn(async move |this, cx| {
            let Ok((applied, result)) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|value| value.device_id() != device)
                {
                    return;
                }
                this.browser.coordinated.replaying = false;
                let Some(controller) = this.browser.coordinated.controller.as_mut() else {
                    return;
                };
                controller.finish_publish();
                if !controller.online() {
                    return;
                }
                match result {
                    Ok(state) if applied => {
                        if let Some(latest) = controller.state()
                            && latest.epoch > state.epoch
                            && latest.owner_device_id != Some(device)
                        {
                            this.reset_remote_audio();
                        } else {
                            controller.reconcile(state);
                        }
                    }
                    Ok(state) => {
                        this.reset_remote_audio();
                        if state.owner_device_id == Some(device) && !state.paused {
                            this.prepare_remote_audio(state.clone(), None, cx);
                        }
                        if let Some(controller) = this.browser.coordinated.controller.as_mut() {
                            controller.reconcile(state);
                        }
                    }
                    Err(error) => this.browser.coordinated.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn stop_for_handoff(&mut self, operation: Uuid, epoch: i64, cx: &mut Context<Self>) {
        if self.coordinated_state().is_none_or(|state| {
            state.epoch != epoch
                || self
                    .connection
                    .as_ref()
                    .is_none_or(|value| Some(value.device_id()) != state.owner_device_id)
        }) {
            return;
        }
        if let Some((id, generation, position)) = self.browser.coordinated.last_stop
            && (id, generation) == (operation, epoch)
        {
            self.acknowledge(operation, epoch, AckPhase::Stopped, Some(position));
            return;
        }
        if self.browser.coordinated.pending_stop == Some((operation, epoch)) {
            return;
        }
        self.browser.coordinated.pending_stop = Some((operation, epoch));
        self.browser.coordinated.audio_request += 1;
        self.browser.was_playing = false;
        let stop = self.browser.player.stop_with_position();
        let task = self
            .runtime
            .spawn(async move { tokio::time::timeout(Duration::from_millis(2500), stop).await });
        cx.spawn(async move |this, cx| {
            let position = task
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(Result::ok)
                .map(milliseconds);
            let _ = this.update(cx, |this, _| {
                if this.browser.coordinated.pending_stop != Some((operation, epoch)) {
                    return;
                }
                this.browser.coordinated.pending_stop = None;
                this.acknowledge(
                    operation,
                    epoch,
                    if position.is_some() {
                        AckPhase::Stopped
                    } else {
                        AckPhase::Failed
                    },
                    position,
                );
                if let Some(position) = position {
                    this.browser.coordinated.last_stop = Some((operation, epoch, position));
                }
            });
        })
        .detach();
    }

    pub(super) fn poll_coordinated(&mut self, cx: &mut Context<Self>) {
        while let Some(message) = self
            .browser
            .coordinated
            .events
            .as_mut()
            .and_then(|events| events.try_recv().ok())
        {
            match message {
                PlaybackMessage::Disconnected => {
                    let session = &mut self.browser.coordinated;
                    if let Some(controller) = session.controller.as_mut() {
                        controller.disconnect();
                    }
                    if session.phase.is_some()
                        || session.prepared.is_some()
                        || session.loading_phase.is_some()
                    {
                        self.reset_remote_audio();
                    }
                    cx.notify();
                }
                PlaybackMessage::Revoked | PlaybackMessage::Event(PlaybackEvent::DeviceRevoked) => {
                    if let Some(controller) = self.browser.coordinated.controller.as_mut() {
                        controller.disconnect();
                    }
                    self.reset_remote_audio();
                    self.browser.coordinated.message = ClientError::PairingRequired.to_string();
                    cx.notify();
                }
                PlaybackMessage::Event(event) => match event {
                    PlaybackEvent::PlaybackState { state } => self.apply_remote_state(state, cx),
                    PlaybackEvent::Prepare {
                        operation_id,
                        epoch,
                        state,
                    } => {
                        if self
                            .coordinated_state()
                            .is_some_and(|current| current.epoch == epoch)
                        {
                            if self.browser.coordinated.prepared == Some((operation_id, epoch)) {
                                self.acknowledge(operation_id, epoch, AckPhase::Ready, None);
                            } else if self
                                .browser
                                .coordinated
                                .phase
                                .as_ref()
                                .is_none_or(|phase| phase.operation != operation_id)
                                && self.browser.coordinated.loading_phase
                                    != Some((operation_id, epoch))
                            {
                                self.prepare_remote_audio(
                                    state,
                                    Some((operation_id, epoch, None)),
                                    cx,
                                );
                            }
                        }
                    }
                    PlaybackEvent::Stop {
                        operation_id,
                        epoch,
                    } => self.stop_for_handoff(operation_id, epoch, cx),
                    PlaybackEvent::Start {
                        operation_id,
                        epoch,
                        state,
                    } => {
                        if self.browser.coordinated.last_start == Some((operation_id, epoch))
                            && self
                                .coordinated_state()
                                .is_some_and(|state| state.epoch == epoch)
                        {
                            self.acknowledge(operation_id, epoch, AckPhase::Started, None);
                        } else if state.epoch == epoch
                            && self.browser.coordinated.controller.as_mut().is_some_and(
                                |controller| controller.accept_start(operation_id, &state),
                            )
                        {
                            let paused = state.paused;
                            self.browser.coordinated.last_report = None;
                            self.prepare_remote_audio(
                                state,
                                Some((operation_id, epoch, Some(paused))),
                                cx,
                            );
                            self.browser.coordinated.message.clear();
                        }
                    }
                    PlaybackEvent::TransferFailed {
                        operation_id,
                        state,
                        ..
                    } => {
                        let session = &self.browser.coordinated;
                        if session.prepared.is_some_and(|(id, _)| id == operation_id)
                            || session
                                .loading_phase
                                .is_some_and(|(id, _)| id == operation_id)
                            || session
                                .phase
                                .as_ref()
                                .is_some_and(|phase| phase.operation == operation_id)
                        {
                            self.reset_remote_audio();
                        }
                        self.apply_remote_state(state, cx);
                        self.browser.coordinated.message =
                            "Перенос воспроизведения не завершён.".into();
                        cx.notify();
                    }
                    PlaybackEvent::DevicePresence { .. } => self.refresh_devices(cx),
                    PlaybackEvent::CatalogChanged => self.update_local_catalog(cx),
                    _ => {}
                },
            }
        }
        self.poll_audio_phase();
        self.report_if_due();
    }

    fn report_if_due(&mut self) {
        let status = self.browser.status.borrow().clone();
        if !self.browser.player.is_current(&status) {
            return;
        }
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let session = &mut self.browser.coordinated;
        if session.phase.is_some()
            || session.loading_phase.is_some()
            || session.pending_stop.is_some()
            || session.replaying
            || !matches!(status.state, AudioState::Playing | AudioState::Paused)
            || session
                .last_report
                .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        let Some(controller) = session.controller.as_mut() else {
            return;
        };
        let paused = status.state == AudioState::Paused;
        if controller.state().is_none_or(|state| {
            state.track_id != status.track_id
                || state.paused != paused
                || (paused && state.last_report_sequence > 0)
        }) {
            return;
        }
        let Some(report) = controller.report(milliseconds(status.position), paused) else {
            return;
        };
        session.last_report = Some(Instant::now());
        self.runtime.spawn(async move {
            let _ = connection.playback_report(&report).await;
        });
    }

    #[inline(never)]
    pub(super) fn render_devices(&self, cx: &mut Context<Self>) -> AnyElement {
        let session = &self.browser.coordinated;
        let state = self.transport_state();
        let mut panel = div().flex().flex_col().gap_1().child(
            Button::new("devices")
                .label("Устройства")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.browser.coordinated.devices_open = !this.browser.coordinated.devices_open;
                    if this.browser.coordinated.devices_open {
                        this.refresh_devices(cx);
                    }
                    cx.notify();
                })),
        );
        if !session.message.is_empty() {
            panel = panel.child(session.message.clone());
        }
        if session.takeover.is_some() {
            panel = panel
                .child("Другое устройство может продолжать играть без связи.")
                .child(
                    Button::new("override-owner")
                        .label("Играть здесь")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(queue) = this.browser.coordinated.takeover.clone() {
                                this.send_remote_action(PlaybackAction::PlayHere(queue), true, cx);
                            }
                        })),
                )
                .child(
                    Button::new("cancel-override")
                        .label("Отмена")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.browser.coordinated.takeover = None;
                            cx.notify();
                        })),
                );
        }
        if session.devices_open {
            let mut list = div()
                .id("playback-devices")
                .max_h(px(100.))
                .overflow_y_scroll();
            for (index, device) in session.devices.iter().enumerate() {
                let id = device.id;
                let owner = state.is_some_and(|state| state.owner_device_id == Some(id));
                let online = state.is_some() && device.online;
                let current = self
                    .connection
                    .as_ref()
                    .is_some_and(|connection| connection.device_id() == id);
                let status = if owner {
                    "Воспроизводит"
                } else if online {
                    "На связи"
                } else {
                    "Не на связи"
                };
                list = list.child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(format!(
                            "{}{} · {status}",
                            device.device_name,
                            if current {
                                " (это устройство)"
                            } else {
                                ""
                            }
                        ))
                        .child(
                            Button::new(("transfer-to", index))
                                .label("Перенести сюда")
                                .disabled(
                                    owner
                                        || !online
                                        || state.is_none_or(|value| {
                                            value.owner_device_id.is_none()
                                                || value.track_id.is_none()
                                        })
                                        || session.command,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remote_action(
                                        PlaybackAction::Transfer {
                                            target_device_id: id,
                                        },
                                        cx,
                                    );
                                })),
                        ),
                );
            }
            panel = panel.child(list);
        }
        panel.into_any_element()
    }
}

pub(super) fn milliseconds(position: Duration) -> i64 {
    i64::try_from(position.as_millis()).unwrap_or(i64::MAX)
}
