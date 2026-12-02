mod common;

use common::TestServer;
use dagaz_protocol::{
    AckPhase, PairRequest, PairResponse, Platform, PlaybackAck, PlaybackAction, PlaybackCommand,
    PlaybackReport, PlaybackState, QueueUpdate, Repeat,
};
use futures_util::StreamExt;
use reqwest::StatusCode;
use serde_json::Value;
use std::time::Duration;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use uuid::Uuid;

async fn state(server: &TestServer) -> PlaybackState {
    server
        .http
        .get(format!("{}/api/v1/playback", server.url))
        .bearer_auth(&server.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn command(server: &TestServer, token: &str, command: &PlaybackCommand) -> reqwest::Response {
    server
        .http
        .post(format!("{}/api/v1/playback/commands", server.url))
        .bearer_auth(token)
        .json(command)
        .send()
        .await
        .unwrap()
}

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn socket(server: &TestServer, token: &str) -> Socket {
    let url = server.url.replacen("http://", "ws://", 1) + "/api/v1/events";
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    connect_async(request).await.unwrap().0
}

async fn event(socket: &mut Socket, name: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = socket.next().await.unwrap().unwrap();
            if let Message::Text(json) = frame {
                let value: Value = serde_json::from_str(&json).unwrap();
                if value["type"] == name {
                    return value;
                }
            }
        }
    })
    .await
    .unwrap()
}

async fn pair(server: &TestServer) -> PairResponse {
    let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
    server
        .http
        .post(format!("{}/api/v1/pair", server.url))
        .json(&PairRequest {
            pairing_code: code,
            device_name: "Poco fixture".into(),
            platform: Platform::Android,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn play_here(epoch: i64, track: Uuid) -> PlaybackCommand {
    PlaybackCommand {
        operation_id: Uuid::new_v4(),
        expected_epoch: epoch,
        action: PlaybackAction::PlayHere(QueueUpdate {
            queue: vec![track, track],
            play_order: vec![1, 0],
            queue_index: Some(1),
            position_ms: 0,
            repeat: Repeat::All,
            shuffle_seed: Some(17),
        }),
    }
}

fn transfer(playing: &PlaybackState, target: Uuid) -> PlaybackCommand {
    PlaybackCommand {
        operation_id: Uuid::new_v4(),
        expected_epoch: playing.epoch,
        action: PlaybackAction::Transfer {
            target_device_id: target,
        },
    }
}

async fn ack(
    server: &TestServer,
    token: &str,
    phase: AckPhase,
    frame: &Value,
    position_ms: Option<i64>,
) -> reqwest::Response {
    server
        .http
        .post(format!("{}/api/v1/playback/acks", server.url))
        .bearer_auth(token)
        .json(&PlaybackAck {
            operation_id: serde_json::from_value(frame["operation_id"].clone()).unwrap(),
            epoch: frame["epoch"].as_i64().unwrap(),
            phase,
            position_ms,
            error: None,
        })
        .send()
        .await
        .unwrap()
}

async fn advance_time(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn transfer_fences_old_owner_and_is_idempotent() {
    let server = TestServer::spawn().await;
    let phone = pair(&server).await;
    let mut source = socket(&server, &server.token).await;
    let mut target = socket(&server, &phone.token).await;
    event(&mut source, "playback_state").await;
    event(&mut target, "playback_state").await;
    let audio = common::audio::import(&server, "tone.flac").await;
    assert!(event(&mut target, "job_changed").await["job_id"].is_string());
    event(&mut target, "catalog_changed").await;
    let request = play_here(state(&server).await.epoch, audio.id);
    let playing: PlaybackState = command(&server, &server.token, &request)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let first = transfer(&playing, phone.device_id);
    let second = transfer(&playing, phone.device_id);
    let (a, b) = tokio::join!(
        command(&server, &phone.token, &first),
        command(&server, &phone.token, &second)
    );
    let (accepted, rejected, winning) = if a.status().is_success() {
        (a, b, &first)
    } else {
        (b, a, &second)
    };
    assert_eq!(rejected.status(), StatusCode::CONFLICT);
    let receipt: PlaybackState = accepted.error_for_status().unwrap().json().await.unwrap();
    let prepare = event(&mut target, "prepare").await;
    assert_eq!(prepare["operation_id"], winning.operation_id.to_string());
    assert_eq!(state(&server).await, playing);
    assert_eq!(
        ack(&server, &server.token, AckPhase::Ready, &prepare, None)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    ack(&server, &phone.token, AckPhase::Ready, &prepare, None)
        .await
        .error_for_status()
        .unwrap();
    let stop = event(&mut source, "stop").await;
    assert_eq!(
        state(&server).await.owner_device_id,
        playing.owner_device_id
    );
    let position = audio.duration_ms.min(4500);
    ack(
        &server,
        &server.token,
        AckPhase::Stopped,
        &stop,
        Some(position),
    )
    .await
    .error_for_status()
    .unwrap();
    let start = event(&mut target, "start").await;
    let waiting = state(&server).await;
    assert!(waiting.paused);
    assert_eq!(waiting.owner_device_id, Some(phone.device_id));
    assert!(waiting.epoch > playing.epoch);
    assert_eq!(
        ack(
            &server,
            &server.token,
            AckPhase::Stopped,
            &stop,
            Some(position)
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let started: PlaybackState = ack(&server, &phone.token, AckPhase::Started, &start, None)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!started.paused);
    assert_eq!(started.position_ms, position);
    assert_eq!(started.queue_index, Some(1));
    assert_eq!(started.play_order, vec![1, 0]);
    drop(source);
    let mut source = socket(&server, &server.token).await;
    let reconnected: PlaybackState =
        serde_json::from_value(event(&mut source, "playback_state").await["state"].clone())
            .unwrap();
    assert_eq!(reconnected, started);
    let replace = PlaybackCommand {
        operation_id: Uuid::new_v4(),
        expected_epoch: started.epoch,
        action: PlaybackAction::ReplaceQueue(QueueUpdate {
            queue: vec![],
            play_order: vec![],
            queue_index: None,
            position_ms: 0,
            repeat: Repeat::Off,
            shuffle_seed: None,
        }),
    };
    assert_eq!(
        command(&server, &server.token, &replace).await.status(),
        StatusCode::CONFLICT
    );
    let report = server
        .http
        .post(format!("{}/api/v1/playback/reports", server.url))
        .bearer_auth(&server.token)
        .json(&PlaybackReport {
            epoch: started.epoch,
            sequence: 99,
            track_id: audio.id,
            queue_index: 1,
            position_ms: 0,
            paused: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(report.status(), StatusCode::CONFLICT);
    let replay: PlaybackState = command(&server, &phone.token, winning)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(replay, receipt);
    assert_eq!(state(&server).await, started);
    let back = transfer(&started, playing.owner_device_id.unwrap());
    command(&server, &server.token, &back)
        .await
        .error_for_status()
        .unwrap();
    let prepare = event(&mut source, "prepare").await;
    ack(&server, &server.token, AckPhase::Ready, &prepare, None)
        .await
        .error_for_status()
        .unwrap();
    let stop = event(&mut target, "stop").await;
    ack(
        &server,
        &phone.token,
        AckPhase::Stopped,
        &stop,
        Some(position),
    )
    .await
    .error_for_status()
    .unwrap();
    let start = event(&mut source, "start").await;
    advance_time(4).await;
    assert_eq!(
        event(&mut source, "transfer_failed").await["code"],
        "start_timeout"
    );
    let failed = state(&server).await;
    assert!(failed.paused);
    assert_eq!(failed.position_ms, position);
    assert_eq!(failed.owner_device_id, playing.owner_device_id);
    assert_eq!(
        ack(&server, &server.token, AckPhase::Started, &start, None)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    drop((source, target));
    server.finish().await;
}

#[tokio::test]
async fn failed_handoffs_and_restart_do_not_start_target() {
    let mut server = TestServer::spawn().await;
    let phone = pair(&server).await;
    let audio = common::audio::import(&server, "tone.flac").await;
    let mut source = socket(&server, &server.token).await;
    let mut target = socket(&server, &phone.token).await;
    event(&mut source, "playback_state").await;
    event(&mut target, "playback_state").await;
    let request = play_here(state(&server).await.epoch, audio.id);
    let playing: PlaybackState = command(&server, &server.token, &request)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let first = transfer(&playing, phone.device_id);
    command(&server, &server.token, &first)
        .await
        .error_for_status()
        .unwrap();
    event(&mut target, "prepare").await;
    advance_time(11).await;
    assert_eq!(
        event(&mut target, "transfer_failed").await["code"],
        "prepare_timeout"
    );
    assert_eq!(state(&server).await, playing);
    let second = transfer(&playing, phone.device_id);
    command(&server, &server.token, &second)
        .await
        .error_for_status()
        .unwrap();
    let prepare = event(&mut target, "prepare").await;
    ack(&server, &phone.token, AckPhase::Ready, &prepare, None)
        .await
        .error_for_status()
        .unwrap();
    event(&mut source, "stop").await;
    drop(source);
    advance_time(4).await;
    assert_eq!(
        event(&mut target, "transfer_failed").await["code"],
        "stop_timeout"
    );
    let paused = state(&server).await;
    assert_eq!(paused.owner_device_id, playing.owner_device_id);
    assert!(paused.paused);
    let mut source = socket(&server, &server.token).await;
    event(&mut source, "playback_state").await;
    let third = transfer(&paused, phone.device_id);
    let accepted: PlaybackState = command(&server, &server.token, &third)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    event(&mut target, "prepare").await;
    drop((source, target));
    server.restart().await;
    let recovered = state(&server).await;
    assert!(recovered.epoch > accepted.epoch);
    assert!(recovered.paused);
    assert_eq!(recovered.owner_device_id, playing.owner_device_id);
    let replay: PlaybackState = command(&server, &server.token, &third)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(replay, accepted);
    let remote_resume = PlaybackCommand {
        operation_id: Uuid::new_v4(),
        expected_epoch: recovered.epoch,
        action: PlaybackAction::Resume,
    };
    let disconnected_owner: PlaybackState = command(&server, &phone.token, &remote_resume)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!disconnected_owner.paused);
    let forced: PlaybackState = command(
        &server,
        &phone.token,
        &play_here(disconnected_owner.epoch, audio.id),
    )
    .await
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(forced.owner_device_id, Some(phone.device_id));
    assert!(!forced.paused);
    let mut target = socket(&server, &phone.token).await;
    event(&mut target, "playback_state").await;
    let revoked = server
        .http
        .delete(format!("{}/api/v1/devices/{}", server.url, phone.device_id))
        .bearer_auth(&server.token)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
    event(&mut target, "device_revoked").await;
    assert!(matches!(
        target.next().await.unwrap().unwrap(),
        Message::Close(_)
    ));
    let revoked_state = state(&server).await;
    assert!(revoked_state.paused);
    assert_eq!(revoked_state.owner_device_id, None);
    assert_eq!(
        command(&server, &phone.token, &first).await.status(),
        StatusCode::UNAUTHORIZED
    );
    server.finish().await;
}

#[tokio::test]
async fn pause_fences_heartbeat_and_replays_original_result() {
    let server = TestServer::spawn().await;
    let remote = pair(&server).await;
    let track = common::audio::import(&server, "tone.flac").await.id;
    let initial = state(&server).await;
    let play = play_here(initial.epoch, track);
    let playing: PlaybackState = command(&server, &server.token, &play)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!playing.paused);
    let owner_report = PlaybackReport {
        epoch: playing.epoch,
        sequence: 1,
        track_id: track,
        queue_index: 1,
        position_ms: 100,
        paused: false,
    };
    let progress = server
        .http
        .post(format!("{}/api/v1/playback/reports", server.url))
        .bearer_auth(&server.token);
    let recorded: PlaybackState = progress
        .try_clone()
        .unwrap()
        .json(&owner_report)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(recorded.epoch, playing.epoch);
    assert_eq!(recorded.last_report_sequence, 1);
    assert_eq!(recorded.position_ms, 100);
    let duplicate = progress.json(&owner_report).send().await.unwrap();
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    let pause = PlaybackCommand {
        operation_id: Uuid::new_v4(),
        expected_epoch: playing.epoch,
        action: PlaybackAction::Pause,
    };
    let paused: PlaybackState = command(&server, &remote.token, &pause)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused.paused);
    assert!(paused.epoch > playing.epoch);
    assert_eq!(paused.owner_device_id, playing.owner_device_id);
    assert_eq!(paused.position_ms, recorded.position_ms);
    let report = server
        .http
        .post(format!("{}/api/v1/playback/reports", server.url))
        .bearer_auth(&server.token)
        .json(&PlaybackReport {
            epoch: playing.epoch,
            sequence: 99,
            track_id: track,
            queue_index: 1,
            position_ms: 500,
            paused: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(report.status(), StatusCode::CONFLICT);
    let replay: PlaybackState = command(&server, &server.token, &play)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(replay, playing);
    assert_eq!(state(&server).await, paused);
    server.finish().await;
}
