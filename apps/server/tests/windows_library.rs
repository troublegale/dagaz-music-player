#![cfg(windows)]
mod common;

use common::TestServer;
use dagaz_protocol::{JobStatus, Quality};
use dagaz_windows::{ServerConnection, UploadDraft};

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
