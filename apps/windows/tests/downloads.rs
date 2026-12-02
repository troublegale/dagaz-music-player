use dagaz_protocol::{AudioFormat, MediaDescriptor, Quality, Track};
use dagaz_windows::downloads::OfflineStore;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[tokio::test]
async fn downloads_share_copy_survive_revisions_and_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let store = OfflineStore::open(dir.path(), "http://127.0.0.1:19000/")
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let track = Track {
        id,
        revision: 1,
        title: Some("Ночная музыка".into()),
        filename: "tone.flac".into(),
        artist: None,
        artist_id: None,
        album_id: None,
        album: None,
        album_artist: None,
        track_number: None,
        disc_number: None,
        duration_ms: 1000,
        format: AudioFormat::Flac,
        artwork_id: None,
        original_bytes: 3,
        ready_qualities: vec![Quality::Original],
    };
    let media = MediaDescriptor {
        track_id: id,
        revision: 1,
        requested_quality: Quality::Original,
        effective_quality: Quality::Original,
        byte_length: 3,
        sha256: format!("{:x}", Sha256::digest(b"abc")),
        etag: "\"one\"".into(),
        url: String::new(),
    };
    store.record_track(&track, false).await.unwrap();
    let copy = store.partial_path(&media).unwrap();
    tokio::fs::write(&copy, b"abc").await.unwrap();
    store.publish(&media).await.unwrap();
    let one = Uuid::new_v4();
    let two = Uuid::new_v4();
    store.save_selection(one, "Первый", &[id]).await.unwrap();
    store
        .save_selection(two, "Второй", &[id, id])
        .await
        .unwrap();
    store.remove_selection(one).await.unwrap();
    let ready = store.ready(id).await.unwrap().unwrap();
    assert_eq!(tokio::fs::read(&ready.path).await.unwrap(), b"abc");
    let replacement = MediaDescriptor {
        revision: 2,
        sha256: format!("{:x}", Sha256::digest(b"xyz")),
        ..media
    };
    tokio::fs::write(store.partial_path(&replacement).unwrap(), b"bad")
        .await
        .unwrap();
    assert!(store.publish(&replacement).await.is_err());
    assert_eq!(store.ready(id).await.unwrap().unwrap().revision, 1);
    let part = store.partial_path(&replacement).unwrap();
    tokio::fs::write(&part, b"xyz").await.unwrap();
    tokio::fs::create_dir(part.with_extension("audio"))
        .await
        .unwrap();
    assert!(matches!(
        store.publish(&replacement).await,
        Err(dagaz_windows::ClientError::Storage)
    ));
    assert_eq!(tokio::fs::read(&ready.path).await.unwrap(), b"abc");
    store
        .record_track(
            &Track {
                revision: 2,
                ..track
            },
            true,
        )
        .await
        .unwrap();
    drop(store);
    let store = OfflineStore::open(dir.path(), "http://127.0.0.1:19000/")
        .await
        .unwrap();
    assert_eq!(store.selection_tracks(two).await.unwrap().len(), 2);
    let results = store.search("НОЧНАЯ").await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].deleted);
    assert_eq!(
        tokio::fs::read(&store.ready(id).await.unwrap().unwrap().path)
            .await
            .unwrap(),
        b"abc"
    );
    store.remove_selection(two).await.unwrap();
    assert!(store.ready(id).await.unwrap().is_none());
}
