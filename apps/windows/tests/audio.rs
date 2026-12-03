use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use dagaz_protocol::{PairResponse, Quality};
use dagaz_windows::{
    ClientError, ServerConnection,
    range_source::{RANGE_BYTES, RangeReader},
};
use std::{
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
struct AudioFixture {
    bytes: Arc<Vec<u8>>,
    invalid_range: Arc<AtomicBool>,
    unavailable: Arc<AtomicBool>,
    requested: Arc<std::sync::atomic::AtomicUsize>,
    requested_tracks: Arc<std::sync::Mutex<std::collections::HashSet<Uuid>>>,
}

async fn media(
    State(fixture): State<AudioFixture>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if fixture.unavailable.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    assert!(headers.contains_key("authorization"));
    let length = fixture.bytes.len();
    let mut response_headers = HeaderMap::new();
    response_headers.insert("ETag", "\"version-one\"".parse().unwrap());
    response_headers.insert("X-Content-SHA256", "a".repeat(64).parse().unwrap());
    response_headers.insert("X-Effective-Quality", "original".parse().unwrap());
    response_headers.insert("Accept-Ranges", "bytes".parse().unwrap());
    if let Some(range) = headers.get("Range") {
        assert_eq!(headers["If-Match"], "\"version-one\"");
        let (start, end) = range
            .to_str()
            .unwrap()
            .strip_prefix("bytes=")
            .unwrap()
            .split_once('-')
            .unwrap();
        let start = start.parse::<usize>().unwrap();
        let end = end.parse::<usize>().unwrap();
        assert!(end - start < RANGE_BYTES);
        fixture.requested_tracks.lock().unwrap().insert(id);
        fixture
            .requested
            .fetch_add(end - start + 1, Ordering::Relaxed);
        let declared_start = start + usize::from(fixture.invalid_range.load(Ordering::SeqCst));
        response_headers.insert(
            "Content-Range",
            format!("bytes {declared_start}-{end}/{length}")
                .parse()
                .unwrap(),
        );
        return (
            StatusCode::PARTIAL_CONTENT,
            response_headers,
            fixture.bytes[start..=end].to_vec(),
        )
            .into_response();
    }
    response_headers.insert("Content-Length", length.to_string().parse().unwrap());
    (StatusCode::OK, response_headers).into_response()
}

async fn fixture(
    bytes: Vec<u8>,
) -> (
    Arc<ServerConnection>,
    AudioFixture,
    tokio::task::JoinHandle<()>,
) {
    let state = AudioFixture {
        bytes: Arc::new(bytes),
        invalid_range: Arc::new(AtomicBool::new(false)),
        unavailable: Arc::new(AtomicBool::new(false)),
        requested: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        requested_tracks: Default::default(),
    };
    let app = Router::new()
        .route(
            "/api/v1/pair",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(PairResponse {
                        device_id: Uuid::new_v4(),
                        token: "a".repeat(64),
                    }),
                )
            }),
        )
        .route("/api/v1/tracks/{id}/media", get(media))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let connection = ServerConnection::pair(address, "fixture", "PC")
        .await
        .unwrap();
    (Arc::new(connection), state, task)
}

#[tokio::test(flavor = "multi_thread")]
async fn range_reads_seek_validate_and_cancel() {
    let bytes = (0..(RANGE_BYTES * 3))
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let (connection, state, server) = fixture(bytes).await;
    let media = connection
        .media(Uuid::new_v4(), 1, Quality::Original)
        .await
        .unwrap();
    state.invalid_range.store(true, Ordering::SeqCst);
    assert!(matches!(
        connection.audio_range(&media, 12, 64).await,
        Err(ClientError::InvalidResponse)
    ));
    state.invalid_range.store(false, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let waiting = Arc::new(AtomicBool::new(false));
    let mut reader = RangeReader::new(
        connection,
        media,
        tokio::runtime::Handle::current(),
        cancel.clone(),
        waiting.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let expected = state.bytes.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut buffer = [0; 32];
        reader.read_exact(&mut buffer).unwrap();
        assert_eq!(&buffer, &expected[..32]);
        let offset = RANGE_BYTES * 2 + 17;
        reader.seek(SeekFrom::Start(offset as u64)).unwrap();
        reader.read_exact(&mut buffer).unwrap();
        assert_eq!(&buffer, &expected[offset..offset + 32]);
        reader
    });
    let mut reader = task.await.unwrap();
    state.unavailable.store(true, Ordering::SeqCst);
    let blocked = tokio::task::spawn_blocking(move || {
        reader.seek(SeekFrom::Start(1)).unwrap();
        reader.read(&mut [0; 4])
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !waiting.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    assert!(
        tokio::time::timeout(Duration::from_millis(500), blocked)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    server.abort();
}

#[cfg(feature = "ui")]
#[tokio::test(flavor = "multi_thread")]
async fn windows_decodes_all_formats_and_starts_before_entire_wav_is_requested() {
    use rodio::Source;
    let pcm = 44100u32 * 2 * 90;
    let mut wave = Vec::with_capacity(pcm as usize + 44);
    wave.extend_from_slice(b"RIFF");
    wave.extend_from_slice(&(pcm + 36).to_le_bytes());
    wave.extend_from_slice(b"WAVEfmt ");
    wave.extend_from_slice(&16u32.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&44100u32.to_le_bytes());
    wave.extend_from_slice(&88200u32.to_le_bytes());
    wave.extend_from_slice(&2u16.to_le_bytes());
    wave.extend_from_slice(&16u16.to_le_bytes());
    wave.extend_from_slice(b"data");
    wave.extend_from_slice(&pcm.to_le_bytes());
    wave.resize(pcm as usize + 44, 0);

    for (bytes, target) in [
        (wave, Duration::from_secs(45)),
        (
            include_bytes!("../../../fixtures/audio/profiles/high.mp3").to_vec(),
            Duration::from_secs(1),
        ),
        (
            include_bytes!("../../../fixtures/audio/tone.flac").to_vec(),
            Duration::from_millis(40),
        ),
    ] {
        let (connection, state, server) = fixture(bytes).await;
        let media = connection
            .media(Uuid::new_v4(), 1, Quality::Original)
            .await
            .unwrap();
        let runtime = tokio::runtime::Handle::current();
        let length = media.byte_length as u64;
        tokio::task::spawn_blocking(move || {
            let reader = RangeReader::new(
                connection,
                media,
                runtime,
                CancellationToken::new(),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            );
            let mut decoder = rodio::Decoder::builder()
                .with_data(std::io::BufReader::new(reader))
                .with_byte_len(length)
                .with_seekable(true)
                .build()
                .unwrap();
            assert!(decoder.next().is_some());
            if target.as_secs() == 45 {
                assert!(state.requested.load(Ordering::Relaxed) < length as usize);
            }
            decoder.try_seek(target).unwrap();
            assert!(decoder.next().is_some());
        })
        .await
        .unwrap();
        server.abort();
    }
}

#[cfg(all(windows, feature = "ui"))]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Windows audio output device"]
async fn user_pause_survives_reconnect_and_seek() {
    use dagaz_protocol::{AudioFormat, Track};
    use dagaz_windows::audio::{AudioPlayer, AudioState, AudioStatus};
    use tokio::sync::watch;

    async fn wait(status: &mut watch::Receiver<AudioStatus>, target: AudioState) -> AudioStatus {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let value = status.borrow_and_update().clone();
                assert_ne!(value.state, AudioState::Failed, "{:?}", value.error);
                if value.state == target {
                    return value;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap()
    }

    let bytes = include_bytes!("../../../fixtures/audio/profiles/high.mp3").to_vec();
    let (connection, fixture, server) = fixture(bytes).await;
    let (player, mut status) = AudioPlayer::new(tokio::runtime::Handle::current());
    let id = Uuid::new_v4();
    let track = Track {
        id,
        revision: 1,
        filename: "tone.mp3".into(),
        title: None,
        artist: None,
        artist_id: None,
        album_id: None,
        album: None,
        album_artist: None,
        track_number: None,
        disc_number: None,
        duration_ms: 30_000,
        format: AudioFormat::Mp3,
        artwork_id: None,
        original_bytes: fixture.bytes.len() as i64,
        ready_qualities: vec![Quality::Original],
    };
    fixture.unavailable.store(true, Ordering::SeqCst);
    player.prepare(connection.clone(), track.clone(), Quality::Original);
    wait(&mut status, AudioState::Waiting).await;
    player.pause();
    fixture.unavailable.store(false, Ordering::SeqCst);
    wait(&mut status, AudioState::Paused).await;
    player.seek(Duration::from_secs(12));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let current = status.borrow_and_update().clone();
            assert_ne!(current.state, AudioState::Failed, "{:?}", current.error);
            if current.state == AudioState::Paused
                && current.position.abs_diff(Duration::from_secs(12)) <= Duration::from_millis(500)
            {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    let next = Uuid::new_v4();
    player.prefetch(
        connection,
        &Track {
            id: next,
            ..track.clone()
        },
        Quality::Original,
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while !fixture.requested_tracks.lock().unwrap().contains(&next) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    player.play();
    wait(&mut status, AudioState::Playing).await;
    player.stop();
    wait(&mut status, AudioState::Stopped).await;
    server.abort();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("download.audio");
    tokio::fs::write(&file, fixture.bytes.as_slice())
        .await
        .unwrap();
    let position = Duration::from_secs(8);
    let generation = player.prepare_local_at(track, file, position, true);
    let prepared = wait(&mut status, AudioState::Paused).await;
    assert_eq!(prepared.generation, generation);
    assert!(prepared.position.abs_diff(position) <= Duration::from_millis(100));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(status.borrow().position, prepared.position);
    player.play();
    wait(&mut status, AudioState::Playing).await;
    let stopped = player.stop_with_position().await.unwrap();
    wait(&mut status, AudioState::Stopped).await;
    assert!(stopped >= prepared.position);
}
