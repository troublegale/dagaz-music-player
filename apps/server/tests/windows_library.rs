#![cfg(windows)]
mod common;

use common::TestServer;
use dagaz_protocol::{JobStatus, MetadataPatch, Patch, Quality, TrackRevision};
use dagaz_windows::{ClientError, ServerConnection, UploadDraft};
use uuid::Uuid;

#[path = "common/handoff_replay.rs"]
mod handoff_replay;

#[cfg(feature = "windows-audio-tests")]
#[path = "windows_library/audio_quality.rs"]
mod audio_quality;

struct ClientProcess(std::process::Child, #[allow(dead_code)] tempfile::TempDir);

impl Drop for ClientProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn windows_playback_transport_follows_server_handoff() {
    use dagaz_protocol::{
        AckPhase, PlaybackAck, PlaybackAction, PlaybackCommand, QueueUpdate, Repeat,
    };
    use dagaz_windows::playback::{PlaybackController, PlaybackEvent, PlaybackMessage, Reconcile};
    use std::{sync::Arc, time::Duration};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    async fn receive(
        events: &mut mpsc::Receiver<PlaybackMessage>,
        condition: impl Fn(&PlaybackEvent) -> bool,
    ) -> PlaybackEvent {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let PlaybackMessage::Event(event) = events.recv().await.unwrap()
                    && condition(&event)
                {
                    return event;
                }
            }
        })
        .await
        .unwrap()
    }

    let server = TestServer::spawn().await;
    let track = common::audio::import_bytes(
        &server,
        "handoff.mp3",
        common::audio::fixture("profiles/high.mp3"),
    )
    .await;
    let mut connections = Vec::new();
    let mut events = Vec::new();
    let cancel = CancellationToken::new();
    for name in ["Source PC", "Target PC"] {
        let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
        let connection = Arc::new(
            ServerConnection::pair(server.url.parse().unwrap(), &code, name)
                .await
                .unwrap(),
        );
        let (send, mut receive_events) = mpsc::channel(16);
        tokio::spawn(connection.clone().playback_events(send, cancel.clone()));
        receive(&mut receive_events, |event| {
            matches!(event, PlaybackEvent::PlaybackState { .. })
        })
        .await;
        connections.push(connection);
        events.push(receive_events);
    }
    let source = &connections[0];
    let target = &connections[1];
    assert!(
        target
            .playback_devices()
            .await
            .unwrap()
            .iter()
            .any(|device| device.id == source.device_id() && device.online)
    );

    let playing = source
        .playback_command(&PlaybackCommand {
            operation_id: Uuid::new_v4(),
            expected_epoch: source.playback_state().await.unwrap().epoch,
            action: PlaybackAction::PlayHere(QueueUpdate {
                queue: vec![track.id, track.id],
                play_order: vec![1, 0],
                queue_index: Some(1),
                position_ms: 0,
                repeat: Repeat::Off,
                shuffle_seed: Some(17),
            }),
        })
        .await
        .unwrap();
    let request = PlaybackCommand {
        operation_id: Uuid::new_v4(),
        expected_epoch: playing.epoch,
        action: PlaybackAction::Transfer {
            target_device_id: target.device_id(),
        },
    };
    target.playback_command(&request).await.unwrap();
    let PlaybackEvent::Prepare {
        operation_id,
        epoch,
        state,
    } = receive(&mut events[1], |event| {
        matches!(event, PlaybackEvent::Prepare { .. })
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(operation_id, request.operation_id);
    assert_eq!(state.play_order, vec![1, 0]);
    target
        .playback_ack(&PlaybackAck {
            operation_id,
            epoch,
            phase: AckPhase::Ready,
            position_ms: None,
            error: None,
        })
        .await
        .unwrap();
    let PlaybackEvent::Stop {
        operation_id,
        epoch,
    } = receive(&mut events[0], |event| {
        matches!(event, PlaybackEvent::Stop { .. })
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(
        source.playback_state().await.unwrap().owner_device_id,
        Some(source.device_id())
    );
    source
        .playback_ack(&PlaybackAck {
            operation_id,
            epoch,
            phase: AckPhase::Stopped,
            position_ms: Some(900),
            error: None,
        })
        .await
        .unwrap();
    let PlaybackEvent::Start {
        operation_id,
        epoch,
        state,
    } = receive(&mut events[1], |event| {
        matches!(event, PlaybackEvent::Start { .. })
    })
    .await
    else {
        unreachable!()
    };
    let mut controller = PlaybackController::new(target.device_id());
    assert_eq!(
        controller.reconcile(target.playback_state().await.unwrap()),
        Reconcile::Apply
    );
    assert!(controller.accept_start(operation_id, &state));
    assert!(!controller.accept_start(operation_id, &state));
    let final_state = target
        .playback_ack(&PlaybackAck {
            operation_id,
            epoch,
            phase: AckPhase::Started,
            position_ms: None,
            error: None,
        })
        .await
        .unwrap();
    assert_eq!(final_state.position_ms, 900);
    assert_eq!(final_state.queue_index, Some(1));
    assert_eq!(final_state.play_order, vec![1, 0]);
    assert!(!final_state.paused);
    assert_eq!(final_state.owner_device_id, Some(target.device_id()));
    cancel.cancel();
    server.finish().await;
}

#[tokio::test]
#[ignore = "requires DAGAZ_WINDOWS_TEST_EXE and a Windows audio device"]
async fn windows_native_handoff_between_profiles() {
    use dagaz_protocol::{PlaybackAction, PlaybackCommand, PlaybackState, QueueUpdate, Repeat};
    use std::{
        process::{Command, Stdio},
        time::Duration,
    };

    async fn wait_until(
        connection: &ServerConnection,
        ready: impl Fn(&PlaybackState) -> bool,
    ) -> PlaybackState {
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let state = connection.playback_state().await.unwrap();
                if ready(&state) {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        })
        .await
        .expect("Windows process did not reach the expected playback state")
    }

    let exe = std::env::var_os("DAGAZ_WINDOWS_TEST_EXE")
        .expect("set the path to the built Windows client");
    let mut server = TestServer::spawn().await;
    let replay = handoff_replay::HandoffReplay::default();
    server.restart_with_router(|app| replay.wrap(app)).await;
    let audio = common::audio::import_bytes(
        &server,
        "native-handoff.mp3",
        common::audio::fixture("profiles/high.mp3"),
    )
    .await;
    let mut windows = Vec::new();
    let mut connections = Vec::new();
    for name in ["Native source", "Native target"] {
        let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
        let connection = ServerConnection::pair(server.url.parse().unwrap(), &code, name)
            .await
            .unwrap();
        let profile = tempfile::tempdir().unwrap();
        connection.save(&profile.path().join("Dagaz")).unwrap();
        let child = Command::new(&exe)
            .env("LOCALAPPDATA", profile.path())
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        windows.push(ClientProcess(child, profile));
        connections.push(connection);
    }
    let source = &connections[0];
    let target = &connections[1];
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            for window in &mut windows {
                assert!(
                    window.0.try_wait().unwrap().is_none(),
                    "Windows client exited"
                );
            }
            let devices = source.playback_devices().await.unwrap();
            if connections.iter().all(|connection| {
                devices
                    .iter()
                    .any(|device| device.id == connection.device_id() && device.online)
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
    source
        .playback_command(&PlaybackCommand {
            operation_id: Uuid::new_v4(),
            expected_epoch: source.playback_state().await.unwrap().epoch,
            action: PlaybackAction::PlayHere(QueueUpdate {
                queue: vec![audio.id, audio.id],
                play_order: vec![1, 0],
                queue_index: Some(1),
                position_ms: 5000,
                repeat: Repeat::Off,
                shuffle_seed: Some(42),
            }),
        })
        .await
        .unwrap();
    let mut owner = source;
    for (index, next) in [target, source].into_iter().enumerate() {
        let current = wait_until(owner, |state| {
            state.owner_device_id == Some(owner.device_id())
                && !state.paused
                && state.last_report_sequence > 0
        })
        .await;
        let command = PlaybackCommand {
            operation_id: Uuid::new_v4(),
            expected_epoch: current.epoch,
            action: PlaybackAction::Transfer {
                target_device_id: next.device_id(),
            },
        };
        if index == 0 {
            replay.transfer(next, &command).await.unwrap();
        } else {
            next.playback_command(&command).await.unwrap();
        }
        let transferred = wait_until(next, |state| {
            state.owner_device_id == Some(next.device_id())
                && !state.paused
                && state.last_report_sequence > 0
        })
        .await;
        assert_eq!(transferred.epoch, current.epoch + 1);
        assert_eq!(transferred.play_order, vec![1, 0]);
        assert_eq!(transferred.queue_index, Some(1));
        assert!(
            (current.position_ms.saturating_sub(500)..current.position_ms + 4000)
                .contains(&transferred.position_ms)
        );
        if index == 0 {
            wait_until(next, |state| {
                state.epoch == transferred.epoch
                    && state.owner_device_id == transferred.owner_device_id
                    && !state.paused
                    && state.position_ms > transferred.position_ms
            })
            .await;
        }
        replay.assert_started_once(command.operation_id);
        owner = next;
    }
    drop(windows);
    server.finish().await;
}

#[tokio::test]
async fn windows_saved_playlist_uses_shared_copy_after_server_deletion() {
    check_saved_playlist_after_deletion(false).await;
}

#[tokio::test]
#[ignore = "requires DAGAZ_WINDOWS_TEST_EXE and a click in the isolated Windows client"]
async fn windows_native_offline_button_removes_only_selected_copy() {
    check_saved_playlist_after_deletion(true).await;
}

async fn check_saved_playlist_after_deletion(check_window: bool) {
    use dagaz_protocol::{ManifestCreate, SelectionKind};
    use dagaz_windows::downloads::{DownloadMode, OfflineStore};
    use tokio_util::sync::CancellationToken;

    let server = TestServer::spawn().await;
    let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
    let connection = ServerConnection::pair(server.url.parse().unwrap(), &code, "Windows offline")
        .await
        .unwrap();
    let track = common::audio::import(&server, "tone.flac").await;
    let playlist = connection
        .create_playlist("Метро".into(), Uuid::new_v4())
        .await
        .unwrap();
    let playlist = connection
        .replace_playlist(&playlist, vec![track.id, track.id], Uuid::new_v4())
        .await
        .unwrap();
    let profile = tempfile::tempdir().unwrap();
    let app_profile = profile.path().join("Dagaz");
    let origin = connection.base_url().as_str().to_owned();
    let store = OfflineStore::open(&app_profile, &origin).await.unwrap();
    store.sync(&connection).await.unwrap();
    let one = Uuid::new_v4();
    let two = Uuid::new_v4();
    let media = connection
        .media(track.id, track.revision, Quality::Original)
        .await
        .unwrap();
    let first_bytes = connection.audio_range(&media, 0, 17).await.unwrap();
    let part = store.partial_path(&media).unwrap();
    tokio::fs::write(&part, first_bytes).await.unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        store
            .download(
                &connection,
                one,
                "Метро",
                ManifestCreate {
                    kind: SelectionKind::Track,
                    id: track.id,
                    quality: Quality::Original,
                },
                DownloadMode::Save,
                cancelled
            )
            .await
            .is_err()
    );
    drop(store);
    let store = OfflineStore::open(&app_profile, &origin).await.unwrap();
    assert_eq!(store.pending().await.unwrap().unwrap().0, one);
    assert!(store.partial_tracks().await.contains(&track.id));
    for (selection, kind, id, quality) in [
        (one, SelectionKind::Track, track.id, Quality::Original),
        (two, SelectionKind::Playlist, playlist.id, Quality::Low),
    ] {
        store
            .download(
                &connection,
                selection,
                "Метро",
                ManifestCreate { kind, id, quality },
                DownloadMode::Save,
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let original = store.ready(track.id).await.unwrap().unwrap();
    assert_eq!(original.quality, Quality::Original);
    assert!(!part.exists());
    store.remove_selection(one).await.unwrap();
    assert_eq!(
        store.ready(track.id).await.unwrap().unwrap().path,
        original.path
    );
    let cover = profile.path().join("cover.png");
    tokio::fs::write(
        &cover,
        include_bytes!("../../../fixtures/artwork/cover.png"),
    )
    .await
    .unwrap();
    let artwork = connection.upload_artwork(&cover).await.unwrap();
    let job = connection
        .edit_metadata(
            vec![TrackRevision {
                track_id: track.id,
                expected_revision: track.revision,
            }],
            MetadataPatch {
                title: Patch::Set("Ночной маршрут".into()),
                album: Patch::Set("По дороге".into()),
                artwork_id: Patch::Set(artwork),
                ..Default::default()
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert!(matches!(job.status, JobStatus::Succeeded));
    store.sync(&connection).await.unwrap();
    let updated = connection.track(track.id).await.unwrap();
    assert_eq!(
        store.search("НОЧНОЙ").await.unwrap()[0].media.revision,
        track.revision
    );
    store
        .download(
            &connection,
            two,
            "Метро",
            ManifestCreate {
                kind: SelectionKind::Playlist,
                id: playlist.id,
                quality: Quality::Low,
            },
            DownloadMode::Refresh,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let refreshed = store.ready(track.id).await.unwrap().unwrap();
    assert_eq!(refreshed.quality, Quality::Original);
    assert_eq!(refreshed.revision, updated.revision);
    let album = Uuid::new_v4();
    store
        .download(
            &connection,
            album,
            "По дороге",
            ManifestCreate {
                kind: SelectionKind::Album,
                id: updated.album_id.unwrap(),
                quality: Quality::Low,
            },
            DownloadMode::Save,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.ready(track.id).await.unwrap().unwrap().path,
        refreshed.path
    );
    store.remove_selection(album).await.unwrap();
    let part = store
        .partial_path(
            &connection
                .media(updated.id, updated.revision, Quality::Original)
                .await
                .unwrap(),
        )
        .unwrap();
    tokio::fs::write(&part, b"partial").await.unwrap();
    connection
        .delete_track(&updated, Uuid::new_v4())
        .await
        .unwrap();
    store.sync(&connection).await.unwrap();
    assert!(!part.exists());
    let preview = connection.playback_state().await.unwrap();
    let offline_playback = connection
        .playback_command(&dagaz_protocol::PlaybackCommand {
            operation_id: Uuid::new_v4(),
            expected_epoch: preview.epoch,
            action: dagaz_protocol::PlaybackAction::PlayHere(dagaz_protocol::QueueUpdate {
                queue: vec![updated.id],
                play_order: vec![0],
                queue_index: Some(0),
                position_ms: 0,
                repeat: dagaz_protocol::Repeat::Off,
                shuffle_seed: None,
            }),
        })
        .await
        .unwrap();
    assert_eq!(offline_playback.track_id, Some(updated.id));
    store.remove_detached_track(updated.id).await.unwrap();
    assert!(store.ready(updated.id).await.unwrap().is_some());
    store
        .download(
            &connection,
            two,
            "Метро",
            ManifestCreate {
                kind: SelectionKind::Playlist,
                id: playlist.id,
                quality: Quality::Low,
            },
            DownloadMode::Refresh,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(store.selection_tracks(two).await.unwrap().is_empty());
    assert!(store.ready(updated.id).await.unwrap().is_some());

    let mp3 = common::audio::import(&server, "profiles/low.mp3").await;
    let playlist = connection
        .create_playlist("Плейлист офлайн".into(), Uuid::new_v4())
        .await
        .unwrap();
    let playlist = connection
        .replace_playlist(&playlist, vec![mp3.id, mp3.id], Uuid::new_v4())
        .await
        .unwrap();
    let saved = Uuid::new_v4();
    store
        .download(
            &connection,
            saved,
            &playlist.name,
            ManifestCreate {
                kind: SelectionKind::Playlist,
                id: playlist.id,
                quality: Quality::Original,
            },
            DownloadMode::Save,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let kept_media = store.ready(mp3.id).await.unwrap().unwrap();
    let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
    let other = ServerConnection::pair(server.url.parse().unwrap(), &code, "Playlist editor")
        .await
        .unwrap();
    other
        .delete_playlist(&playlist, Uuid::new_v4())
        .await
        .unwrap();
    store.sync(&connection).await.unwrap();
    assert!(matches!(
        connection.playlist(playlist.id).await,
        Err(ClientError::MediaGone)
    ));
    assert_eq!(connection.track(mp3.id).await.unwrap().id, mp3.id);
    drop(store);
    server.finish().await;
    let reopened = OfflineStore::open(&app_profile, &origin).await.unwrap();
    let results = reopened.search("НОЧНОЙ").await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].deleted);
    assert!(results[0].detached);
    assert!(reopened.selection_tracks(two).await.unwrap().is_empty());
    assert!(reopened.cover(artwork).await.is_some());
    assert!(
        !tokio::fs::read(&results[0].media.path)
            .await
            .unwrap()
            .is_empty()
    );
    let saved_members = || async {
        reopened
            .selection_tracks(saved)
            .await
            .unwrap()
            .into_iter()
            .map(|track| track.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(saved_members().await, vec![mp3.id, mp3.id]);
    let window = if check_window {
        connection.save(&app_profile).unwrap();
        let exe = std::env::var_os("DAGAZ_WINDOWS_TEST_EXE").expect("set the Windows client path");
        let mut window = ClientProcess(
            std::process::Command::new(exe)
                .env("LOCALAPPDATA", profile.path())
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap(),
            profile,
        );
        println!("Isolated offline window ready for checking the row «Ночной маршрут»");
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            while results[0].media.path.exists() {
                assert!(
                    window.0.try_wait().unwrap().is_none(),
                    "Windows client exited"
                );
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        })
        .await
        .expect("The test download was not removed in the Windows window");
        Some(window)
    } else {
        reopened.remove_detached_track(updated.id).await.unwrap();
        None
    };
    assert!(reopened.ready(updated.id).await.unwrap().is_none());
    assert!(!results[0].media.path.exists());
    assert_eq!(saved_members().await, vec![mp3.id, mp3.id]);
    assert_eq!(
        reopened.ready(mp3.id).await.unwrap().unwrap().path,
        kept_media.path
    );
    drop(reopened);
    drop(window);
}

#[tokio::test]
async fn windows_upload_search_and_read_revision() {
    let mut server = TestServer::spawn().await;
    server.restart().await;
    let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
    let connection = ServerConnection::pair(server.url.parse().unwrap(), &code, "Windows fixture")
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, title) in [
        ("pcm.wav", "Ночной WAV"),
        ("vbr.mp3", "Ночной MP3"),
        ("tone.flac", "Ночной FLAC"),
    ] {
        let file = dir
            .path()
            .join(format!("{title}.{}", name.split('.').next_back().unwrap()));
        let bytes = common::audio::fixture(name);
        std::fs::write(&file, &bytes).unwrap();
        let upload = UploadDraft::open(file).await.unwrap();
        assert!(matches!(
            upload.send(&connection).await.unwrap().status,
            JobStatus::Succeeded
        ));
        let tracks = connection.tracks("", None, None, None).await.unwrap().items;
        let track = tracks
            .iter()
            .find(|track| track.filename.starts_with(title))
            .unwrap();
        let query = track.title.as_deref().unwrap_or(title);
        let found = connection
            .tracks(query, None, None, None)
            .await
            .unwrap()
            .items;
        assert!(found.iter().any(|candidate| candidate.id == track.id));
        let media = connection
            .media(track.id, track.revision, Quality::Original)
            .await
            .unwrap();
        let slice = connection.audio_range(&media, 11, 97).await.unwrap();
        assert_eq!(slice, bytes[11..108]);
    }
    server.finish().await;
}

#[tokio::test]
async fn windows_editor_preserves_partial_conflicts_and_playlist_order() {
    let server = TestServer::spawn().await;
    let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
    let connection =
        ServerConnection::pair(server.url.parse().unwrap(), &code, "Windows editor fixture")
            .await
            .unwrap();
    let first = common::audio::import(&server, "pcm.wav").await;
    let second = common::audio::import(&server, "tone.flac").await;
    let third = common::audio::import(&server, "vbr.mp3").await;
    let revision = |track: &dagaz_protocol::Track| TrackRevision {
        track_id: track.id,
        expected_revision: track.revision,
    };
    let dir = tempfile::tempdir().unwrap();
    let invalid = dir.path().join("bad.png");
    std::fs::write(&invalid, b"wrong bytes").unwrap();
    assert!(matches!(
        connection.upload_artwork(&invalid).await,
        Err(ClientError::InvalidArtwork)
    ));
    let png = dir.path().join("cover.png");
    std::fs::write(&png, include_bytes!("../../../fixtures/artwork/cover.png")).unwrap();
    let artwork = connection.upload_artwork(&png).await.unwrap();
    assert!(
        !connection
            .cover_thumbnail(artwork)
            .await
            .unwrap()
            .is_empty()
    );
    let job = connection
        .edit_metadata(
            vec![revision(&first)],
            MetadataPatch {
                artist: Patch::Set("Новый исполнитель".into()),
                ..Default::default()
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert!(matches!(job.status, JobStatus::Succeeded));
    let batch = connection
        .edit_metadata(
            vec![revision(&first), revision(&second), revision(&third)],
            MetadataPatch {
                artist: Patch::Clear,
                artwork_id: Patch::Set(artwork),
                ..Default::default()
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert!(matches!(batch.status, JobStatus::Partial));
    assert_eq!(batch.errors.len(), 1);
    assert_eq!(batch.errors[0].code, "revision_conflict");
    assert_eq!(
        connection.track(first.id).await.unwrap().artist.as_deref(),
        Some("Новый исполнитель")
    );
    for id in [second.id, third.id] {
        let current = connection.track(id).await.unwrap();
        assert_eq!(current.artist, None);
        assert_eq!(current.artwork_id, Some(artwork));
    }

    let create = Uuid::new_v4();
    let playlist = connection
        .create_playlist("Метро".into(), create)
        .await
        .unwrap();
    let entries = [third.id, first.id, third.id, second.id]
        .into_iter()
        .cycle()
        .take(105)
        .collect::<Vec<_>>();
    let saved = connection
        .replace_playlist(&playlist, entries.clone(), Uuid::new_v4())
        .await
        .unwrap();
    assert!(matches!(
        connection.create_playlist("Метро".into(), create).await,
        Err(ClientError::Conflict)
    ));
    let ordered = connection.playlist_tracks(saved.id).await.unwrap().1;
    assert_eq!(
        ordered
            .into_iter()
            .map(|track| track.id)
            .collect::<Vec<_>>(),
        entries
    );
    let updated = connection
        .rename_playlist(&saved, "Утро".into(), Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(connection.playlist(updated.id).await.unwrap().name, "Утро");
    assert!(matches!(
        connection.delete_playlist(&saved, Uuid::new_v4()).await,
        Err(ClientError::Conflict)
    ));
    connection
        .delete_playlist(&updated, Uuid::new_v4())
        .await
        .unwrap();
    assert!(connection.playlists(None).await.unwrap().items.is_empty());
    assert!(connection.track(first.id).await.is_ok());
    assert!(matches!(
        connection.delete_track(&first, Uuid::new_v4()).await,
        Err(ClientError::Conflict)
    ));
    let current = connection.track(first.id).await.unwrap();
    connection
        .delete_track(&current, Uuid::new_v4())
        .await
        .unwrap();
    assert!(matches!(
        connection.track(first.id).await,
        Err(ClientError::MediaGone)
    ));
    server.finish().await;
}
