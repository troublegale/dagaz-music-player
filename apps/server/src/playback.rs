use crate::{AppError, AppState, auth::Identity, events::Event, operations};
use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
};
use dagaz_protocol::{
    AckPhase, PlaybackAck, PlaybackAction, PlaybackCommand, PlaybackReport, PlaybackState,
    QueueUpdate, Repeat,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

const ROUTE: &str = "playback";

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Phase {
    Prepare,
    Stop,
    Start,
}

#[derive(Serialize, Deserialize)]
struct Handoff {
    id: Uuid,
    source: Uuid,
    target: Uuid,
    phase: Phase,
    next: PlaybackState,
    use_stop_position: bool,
}

impl Handoff {
    fn event(&self, current: &PlaybackState) -> (Uuid, Event) {
        let operation_id = self.id;
        let epoch = current.epoch;
        match self.phase {
            Phase::Prepare => (
                self.target,
                Event::Prepare {
                    operation_id,
                    epoch,
                    state: self.next.clone(),
                },
            ),
            Phase::Stop => (
                self.source,
                Event::Stop {
                    operation_id,
                    epoch,
                },
            ),
            Phase::Start => (
                self.target,
                Event::Start {
                    operation_id,
                    epoch,
                    state: self.next.clone(),
                },
            ),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(match self.phase {
            Phase::Prepare => 10,
            Phase::Stop | Phase::Start => 3,
        })
    }
}

fn conflict(message: &'static str) -> AppError {
    AppError::new(StatusCode::CONFLICT, "playback_conflict", message)
}

fn advance(state: &mut PlaybackState) -> Result<(), AppError> {
    state.epoch = state
        .epoch
        .checked_add(1)
        .ok_or_else(|| AppError::internal("Playback epoch exhausted"))?;
    state.last_report_sequence = 0;
    Ok(())
}

async fn load(db: &mut SqliteConnection) -> Result<(PlaybackState, Option<Handoff>), AppError> {
    let (state, handoff): (String, Option<String>) =
        sqlx::query_as("SELECT state_json,handoff_json FROM playback WHERE id=1")
            .fetch_one(db)
            .await?;
    Ok((
        serde_json::from_str(&state)?,
        handoff.as_deref().map(serde_json::from_str).transpose()?,
    ))
}

async fn save(
    db: &mut SqliteConnection,
    current: &PlaybackState,
    handoff: Option<&Handoff>,
) -> Result<(), AppError> {
    sqlx::query("UPDATE playback SET state_json=?,handoff_json=? WHERE id=1")
        .bind(serde_json::to_string(current)?)
        .bind(handoff.map(serde_json::to_string).transpose()?)
        .execute(db)
        .await?;
    Ok(())
}

pub(crate) async fn initialize(db: &SqlitePool) -> Result<(), AppError> {
    let empty = PlaybackState {
        epoch: 1,
        owner_device_id: None,
        track_id: None,
        queue: Vec::new(),
        play_order: Vec::new(),
        queue_index: None,
        position_ms: 0,
        paused: true,
        repeat: Repeat::Off,
        shuffle_seed: None,
        last_report_sequence: 0,
    };
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT OR IGNORE INTO playback (id,state_json) VALUES(1,?)")
        .bind(serde_json::to_string(&empty)?)
        .execute(&mut *tx)
        .await?;
    let (mut current, handoff) = load(&mut tx).await?;
    if handoff.is_some() {
        advance(&mut current)?;
        current.paused = true;
        save(&mut tx, &current, None).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn is_authorized(db: &SqlitePool, id: Uuid) -> Result<bool, AppError> {
    let mut conn = db.acquire().await?;
    authorized(&mut conn, id).await
}

async fn authorized(db: &mut SqliteConnection, id: Uuid) -> Result<bool, AppError> {
    Ok(
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id=? AND revoked_at IS NULL)",
        )
        .bind(id.to_string())
        .fetch_one(db)
        .await?,
    )
}

async fn transaction(state: &AppState, id: Uuid) -> Result<Transaction<'_, Sqlite>, AppError> {
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    if !authorized(&mut tx, id).await? {
        return Err(AppError::unauthorized());
    }
    Ok(tx)
}

pub(crate) async fn reconnect(
    db: &SqlitePool,
    device: Uuid,
) -> Result<(PlaybackState, Option<Event>), AppError> {
    let (current, pending) = load(&mut *db.acquire().await?).await?;
    let phase = pending
        .map(|handoff| handoff.event(&current))
        .and_then(|(recipient, event)| (recipient == device).then_some(event));
    Ok((current, phase))
}

pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
) -> Result<Json<PlaybackState>, AppError> {
    let (current, _) = load(&mut *state.db.acquire().await?).await?;
    Ok(Json(current))
}

pub(crate) async fn revoke(
    state: &AppState,
    actor: Uuid,
    device: Uuid,
    at: i64,
) -> Result<(), AppError> {
    let _guard = state.playback_lock.lock().await;
    let mut tx = transaction(state, actor).await?;
    let changed = sqlx::query("UPDATE devices SET revoked_at=? WHERE id=? AND revoked_at IS NULL")
        .bind(at)
        .bind(device.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
        != 0;
    if !changed {
        return Ok(());
    }
    let (mut current, pending) = load(&mut tx).await?;
    let active = current.owner_device_id == Some(device);
    if active {
        advance(&mut current)?;
        current.owner_device_id = None;
        current.paused = true;
    }
    let cancelled = pending.as_ref().filter(|handoff| {
        handoff.target == device || (handoff.source == device && handoff.phase != Phase::Start)
    });
    if let Some(handoff) = cancelled
        && !active
        && handoff.phase != Phase::Prepare
    {
        advance(&mut current)?;
        current.paused = true;
    }
    if active || cancelled.is_some() {
        save(
            &mut tx,
            &current,
            pending.as_ref().filter(|_| cancelled.is_none()),
        )
        .await?;
    }
    tx.commit().await?;
    state.events.revoke(device).await;
    if active || cancelled.is_some() {
        broadcast(state, &current);
    }
    if let Some(handoff) = cancelled {
        state.events.send(
            None,
            Event::TransferFailed {
                operation_id: handoff.id,
                code: "device_revoked",
                state: current,
            },
        );
    }
    Ok(())
}

fn broadcast(state: &AppState, current: &PlaybackState) {
    state.events.send(
        None,
        Event::PlaybackState {
            state: current.clone(),
        },
    );
}

fn schedule(state: &Arc<AppState>, pending: &Handoff, current: &PlaybackState) {
    let (recipient, event) = pending.event(current);
    state.events.send(Some(recipient), event);
    let server = Arc::downgrade(state);
    let (id, phase) = (pending.id, pending.phase);
    let deadline = tokio::time::Instant::now() + pending.timeout();
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        let mut logged = false;
        loop {
            let Some(state) = server.upgrade() else {
                break;
            };
            {
                let _guard = state.playback_lock.lock().await;
                match expire(&state, id, phase).await {
                    Ok(()) => break,
                    Err(error) if !logged => {
                        eprintln!("Playback timeout update failed: {error}");
                        logged = true;
                    }
                    Err(_) => {}
                }
            }
            drop(state);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

async fn expire(state: &AppState, id: Uuid, phase: Phase) -> Result<(), AppError> {
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let (mut current, pending) = load(&mut tx).await?;
    if let Some(pending) = pending.filter(|pending| pending.id == id && pending.phase == phase) {
        failed(
            state,
            tx,
            &mut current,
            &pending,
            match phase {
                Phase::Prepare => "prepare_timeout",
                Phase::Stop => "stop_timeout",
                Phase::Start => "start_timeout",
            },
        )
        .await?;
    }
    Ok(())
}

async fn failed(
    state: &AppState,
    mut tx: Transaction<'_, Sqlite>,
    current: &mut PlaybackState,
    pending: &Handoff,
    code: &'static str,
) -> Result<(), AppError> {
    if pending.phase != Phase::Prepare {
        advance(current)?;
        current.paused = true;
    }
    save(&mut tx, current, None).await?;
    tx.commit().await?;
    broadcast(state, current);
    state.events.send(
        None,
        Event::TransferFailed {
            operation_id: pending.id,
            code,
            state: current.clone(),
        },
    );
    Ok(())
}

async fn require_tracks(db: &mut SqliteConnection, queue: &[Uuid]) -> Result<(), AppError> {
    // Paired devices may still play verified local copies of deleted tracks.
    let missing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM json_each(?) q LEFT JOIN tracks t ON t.id=q.value WHERE t.id IS NULL)"
    ).bind(serde_json::to_string(queue)?).fetch_one(db).await?;
    if missing {
        return Err(AppError::invalid("Queue includes an unavailable track"));
    }
    Ok(())
}

fn set_queue(state: &mut PlaybackState, queue: QueueUpdate) {
    state.track_id = queue
        .queue_index
        .and_then(|index| queue.queue.get(index).copied());
    state.queue_index = queue.queue_index;
    state.queue = queue.queue;
    state.play_order = queue.play_order;
    state.position_ms = queue.position_ms;
    state.repeat = queue.repeat;
    state.shuffle_seed = queue.shuffle_seed;
    state.paused |= state.track_id.is_none();
}

fn step(state: &mut PlaybackState, forward: bool) {
    let Some(index) = state.queue_index else {
        return;
    };
    let Some(position) = state.play_order.iter().position(|&entry| entry == index) else {
        return;
    };
    let order = &state.play_order;
    let next = if forward {
        order.get(position + 1)
    } else {
        position.checked_sub(1).and_then(|i| order.get(i))
    };
    let next = next.or_else(|| {
        (state.repeat == Repeat::All)
            .then(|| if forward { order.first() } else { order.last() })
            .flatten()
    });
    if let Some(&next) = next {
        state.queue_index = Some(next);
        state.track_id = Some(state.queue[next]);
    } else if forward {
        state.paused = true;
    }
    state.position_ms = 0;
}

async fn position(
    db: &mut SqliteConnection,
    track: Option<Uuid>,
    ms: i64,
) -> Result<i64, AppError> {
    if ms < 0 {
        return Err(AppError::invalid("Position must be nonnegative"));
    }
    let Some(track) = track else {
        return Ok(0);
    };
    let duration: Option<i64> =
        sqlx::query_scalar("SELECT json_extract(data_json,'$.duration_ms') FROM tracks WHERE id=?")
            .bind(track.to_string())
            .fetch_optional(db)
            .await?;
    Ok(duration.map_or(ms, |duration| ms.min(duration)))
}

pub(crate) async fn command(
    State(state): State<Arc<AppState>>,
    Extension(Identity(device)): Extension<Identity>,
    body: Result<Json<PlaybackCommand>, JsonRejection>,
) -> Result<Json<PlaybackState>, AppError> {
    let Json(command) = body.map_err(|_| AppError::invalid("Invalid playback command"))?;
    let operation = command.operation_id.to_string();
    let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&command)?));
    let _guard = state.playback_lock.lock().await;
    let mut tx = transaction(&state, device).await?;
    if let Some(receipt) =
        operations::recall(&mut tx, device, ROUTE, &operation, &fingerprint).await?
    {
        return Ok(Json(serde_json::from_str(&receipt)?));
    }
    let reused: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM idempotency WHERE route='playback' AND key=?)",
    )
    .bind(&operation)
    .fetch_one(&mut *tx)
    .await?;
    if reused {
        return Err(conflict("Playback operation ID is already in use"));
    }
    let (current, pending) = load(&mut tx).await?;
    if current.epoch != command.expected_epoch || pending.is_some() {
        return Err(conflict("Playback changed or a transfer is in progress"));
    }
    let mut next = current.clone();
    advance(&mut next)?;
    let pending = match command.action {
        PlaybackAction::Transfer {
            target_device_id: target,
        } => {
            let source = current
                .owner_device_id
                .ok_or_else(|| conflict("There is no active device"))?;
            if target == source
                || current.track_id.is_none()
                || !state.events.online(source).await
                || !state.events.online(target).await
                || !authorized(&mut tx, target).await?
            {
                return Err(conflict(
                    "Both playback devices must be online for transfer",
                ));
            }
            next.owner_device_id = Some(target);
            Some(Handoff {
                id: command.operation_id,
                source,
                target,
                phase: Phase::Prepare,
                next: next.clone(),
                use_stop_position: true,
            })
        }
        PlaybackAction::PlayHere(queue) => {
            require_tracks(&mut tx, &queue.queue).await?;
            next.owner_device_id = Some(device);
            next.paused = false;
            set_queue(&mut next, queue);
            if next.track_id.is_none() {
                return Err(AppError::invalid("Play here requires a track"));
            }
            if let Some(source) = current.owner_device_id.filter(|owner| *owner != device)
                && current.track_id.is_some()
                && state.events.online(source).await
            {
                if !state.events.online(device).await {
                    return Err(conflict(
                        "The requesting device must listen for playback events",
                    ));
                }
                Some(Handoff {
                    id: command.operation_id,
                    source,
                    target: device,
                    phase: Phase::Stop,
                    next: next.clone(),
                    use_stop_position: false,
                })
            } else {
                None
            }
        }
        PlaybackAction::Pause => {
            next.paused = true;
            None
        }
        PlaybackAction::Resume => {
            if next.owner_device_id.is_none() || next.track_id.is_none() {
                return Err(conflict("There is no active track"));
            }
            next.paused = false;
            None
        }
        PlaybackAction::Seek { position_ms } => {
            next.position_ms = position_ms;
            None
        }
        PlaybackAction::Next => {
            step(&mut next, true);
            None
        }
        PlaybackAction::Previous => {
            step(&mut next, false);
            None
        }
        PlaybackAction::ReplaceQueue(queue) => {
            if current.owner_device_id != Some(device) {
                return Err(conflict("Only the current device can replace its queue"));
            }
            require_tracks(&mut tx, &queue.queue).await?;
            set_queue(&mut next, queue);
            None
        }
        PlaybackAction::SetModes {
            repeat,
            shuffle_seed,
            play_order,
        } => {
            next.repeat = repeat;
            next.shuffle_seed = shuffle_seed;
            next.play_order = play_order;
            None
        }
    };
    next.position_ms = position(&mut tx, next.track_id, next.position_ms).await?;
    if serde_json::from_value::<PlaybackState>(serde_json::to_value(&next)?).is_err() {
        return Err(AppError::invalid(
            "Invalid queue, shuffle order or track position",
        ));
    }
    let accepted = if pending.is_some() { current } else { next };
    save(&mut tx, &accepted, pending.as_ref()).await?;
    operations::remember(
        &mut tx,
        device,
        ROUTE,
        &operation,
        &fingerprint,
        &serde_json::to_string(&accepted)?,
    )
    .await?;
    tx.commit().await?;
    if let Some(pending) = pending {
        schedule(&state, &pending, &accepted);
    } else {
        broadcast(&state, &accepted);
    }
    Ok(Json(accepted))
}

pub(crate) async fn report(
    State(state): State<Arc<AppState>>,
    Extension(Identity(device)): Extension<Identity>,
    body: Result<Json<PlaybackReport>, JsonRejection>,
) -> Result<Json<PlaybackState>, AppError> {
    let Json(report) = body.map_err(|_| AppError::invalid("Invalid playback report"))?;
    let _guard = state.playback_lock.lock().await;
    let mut tx = transaction(&state, device).await?;
    let (mut current, pending) = load(&mut tx).await?;
    if current.owner_device_id != Some(device)
        || current.epoch != report.epoch
        || current.last_report_sequence >= report.sequence
        || current.track_id != Some(report.track_id)
        || current.queue_index != Some(report.queue_index)
        || pending
            .as_ref()
            .is_some_and(|handoff| handoff.phase == Phase::Start)
        || (current.paused && !report.paused)
    {
        return Err(conflict(
            "Playback report does not match the current owner and state",
        ));
    }
    current.position_ms = position(&mut tx, current.track_id, report.position_ms).await?;
    current.paused = report.paused;
    current.last_report_sequence = report.sequence;
    save(&mut tx, &current, pending.as_ref()).await?;
    tx.commit().await?;
    broadcast(&state, &current);
    Ok(Json(current))
}

pub(crate) async fn ack(
    State(state): State<Arc<AppState>>,
    Extension(Identity(device)): Extension<Identity>,
    body: Result<Json<PlaybackAck>, JsonRejection>,
) -> Result<Json<PlaybackState>, AppError> {
    let Json(ack) = body.map_err(|_| AppError::invalid("Invalid playback acknowledgement"))?;
    let _guard = state.playback_lock.lock().await;
    let mut tx = transaction(&state, device).await?;
    let (mut current, pending) = load(&mut tx).await?;
    let Some(mut pending) = pending.filter(|pending| {
        pending.id == ack.operation_id
            && current.epoch == ack.epoch
            && (if pending.phase == Phase::Stop {
                pending.source
            } else {
                pending.target
            }) == device
    }) else {
        return Err(conflict("Playback acknowledgement is stale"));
    };
    match (pending.phase, ack.phase) {
        (_, AckPhase::Failed) => {
            failed(&state, tx, &mut current, &pending, "device_rejected").await?;
            return Ok(Json(current));
        }
        (Phase::Prepare, AckPhase::Ready) => {
            pending.phase = Phase::Stop;
        }
        (Phase::Stop, AckPhase::Stopped) => {
            let stopped = ack
                .position_ms
                .ok_or_else(|| AppError::invalid("Stopped acknowledgement requires a position"))?;
            current.position_ms = position(&mut tx, current.track_id, stopped).await?;
            if !authorized(&mut tx, pending.target).await?
                || !state.events.online(pending.target).await
            {
                failed(&state, tx, &mut current, &pending, "target_offline").await?;
                return Ok(Json(current));
            }
            let mut next = pending.next.clone();
            if pending.use_stop_position {
                next.position_ms = current.position_ms;
            } else {
                next.position_ms = position(&mut tx, next.track_id, next.position_ms).await?;
            }
            pending.next = next.clone();
            current = next;
            current.paused = true;
            pending.phase = Phase::Start;
        }
        (Phase::Start, AckPhase::Started) => {
            current.paused = pending.next.paused;
            save(&mut tx, &current, None).await?;
            tx.commit().await?;
            broadcast(&state, &current);
            return Ok(Json(current));
        }
        _ => {
            return Err(conflict(
                "Playback acknowledgement does not match the current phase",
            ));
        }
    }
    save(&mut tx, &current, Some(&pending)).await?;
    tx.commit().await?;
    if pending.phase == Phase::Start {
        broadcast(&state, &current);
    }
    schedule(&state, &pending, &current);
    Ok(Json(current))
}
