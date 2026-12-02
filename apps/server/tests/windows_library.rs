#![cfg(windows)]
mod common;

use common::TestServer;
use dagaz_protocol::{JobStatus, MetadataPatch, Patch, Quality, TrackRevision};
use dagaz_windows::{ClientError, ServerConnection, UploadDraft};
use uuid::Uuid;

#[tokio::test]
async fn windows_saved_playlist_uses_shared_copy_after_server_deletion() {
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
    let origin = connection.base_url().as_str().to_owned();
    let store = OfflineStore::open(profile.path(), &origin).await.unwrap();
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
    let store = OfflineStore::open(profile.path(), &origin).await.unwrap();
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
    drop(store);
    server.finish().await;
    let reopened = OfflineStore::open(profile.path(), &origin).await.unwrap();
    let results = reopened.search("НОЧНОЙ").await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].deleted);
    assert_eq!(reopened.selection_tracks(two).await.unwrap().len(), 2);
    assert!(reopened.cover(artwork).await.is_some());
    assert!(
        !tokio::fs::read(&results[0].media.path)
            .await
            .unwrap()
            .is_empty()
    );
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
