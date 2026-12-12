use super::{TestServer, common};
use axum::{extract::Request, http::Method, middleware::Next};
use dagaz_protocol::{JobStatus, ManifestCreate, Quality, SelectionKind};
use dagaz_windows::{
    ServerConnection,
    audio::{AudioPlayer, AudioState, AudioStatus},
    downloads::{DownloadMode, OfflineStore},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn played(status: &mut watch::Receiver<AudioStatus>, generation: u64, track: Uuid) {
    let update = tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| {
            state.generation == generation
                && (state.state == AudioState::Failed
                    || (state.state == AudioState::Playing
                        && state.position >= Duration::from_millis(100)))
        }),
    )
    .await
    .expect("Audio output did not advance")
    .unwrap();
    assert_eq!(update.state, AudioState::Playing, "{:?}", update.error);
    assert_eq!(update.track_id, Some(track));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Windows audio output device and test RustFS"]
async fn windows_plays_all_qualities_and_reports_effective_offline_quality() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut server = TestServer::spawn().await;
    let observed = requests.clone();
    server
        .restart_with_router(|app| {
            app.layer(axum::middleware::from_fn(
                move |request: Request, next: Next| {
                    let observed = observed.clone();
                    async move {
                        if request.method() == Method::GET
                            && request.uri().path().ends_with("/media")
                        {
                            observed
                                .lock()
                                .unwrap()
                                .push(request.uri().query().unwrap_or_default().to_owned());
                        }
                        next.run(request).await
                    }
                },
            ))
        })
        .await;
    let profile = tempfile::tempdir().unwrap();
    let path = profile.path().join("tone.wav");
    assert!(
        std::process::Command::new(&server.config.ffmpeg_path)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=8",
                "-c:a",
                "pcm_s16le"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let wave = common::audio::import_bytes(&server, "tone.wav", std::fs::read(path).unwrap()).await;
    let mp3 = common::audio::import(&server, "profiles/low.mp3").await;
    for track in [&wave, &mp3] {
        let jobs: Vec<String> =
            sqlx::query_scalar("SELECT job_id FROM quality_jobs WHERE track_id=?")
                .bind(track.id.to_string())
                .fetch_all(&server.db)
                .await
                .unwrap();
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            assert!(matches!(
                common::audio::finished(&server, job.parse().unwrap())
                    .await
                    .status,
                JobStatus::Succeeded
            ));
        }
    }
    let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
    let connection = Arc::new(
        ServerConnection::pair(
            server.url.parse().unwrap(),
            &code,
            "Windows quality fixture",
        )
        .await
        .unwrap(),
    );
    let origin = connection.base_url().as_str();
    let store = OfflineStore::open(profile.path(), origin).await.unwrap();
    let (player, mut status) = AudioPlayer::new(tokio::runtime::Handle::current());

    for (quality, query) in [
        (Quality::Original, "quality=original"),
        (Quality::High, "quality=high"),
        (Quality::Low, "quality=low"),
    ] {
        assert_eq!(
            connection
                .media(wave.id, wave.revision, quality)
                .await
                .unwrap()
                .effective_quality,
            quality
        );
        let generation = player.prepare_cached_at(
            connection.clone(),
            wave.clone(),
            quality,
            None,
            (Duration::ZERO, false),
        );
        played(&mut status, generation, wave.id).await;
        player.stop_with_position().await.unwrap();
        let fetched = std::mem::take(&mut *requests.lock().unwrap());
        assert!(
            !fetched.is_empty(),
            "No audio bytes fetched for {quality:?}"
        );
        assert!(
            fetched
                .iter()
                .all(|request| request.split('&').any(|value| value == query)),
            "{fetched:?}"
        );
    }

    for (track, requested, effective) in [
        (&wave, Quality::Low, Quality::Low),
        (&mp3, Quality::High, Quality::Original),
    ] {
        let media = connection
            .media(track.id, track.revision, requested)
            .await
            .unwrap();
        assert_eq!(media.effective_quality, effective);
        store
            .download(
                &connection,
                Uuid::new_v4(),
                &track.filename,
                ManifestCreate {
                    kind: SelectionKind::Track,
                    id: track.id,
                    quality: requested,
                },
                DownloadMode::Save,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let local = store.ready(track.id).await.unwrap().unwrap();
        assert_eq!(local.quality, effective);
        assert_eq!(local.sha256, media.sha256);
    }
    drop(store);
    server.finish().await;

    let store = OfflineStore::open(profile.path(), origin).await.unwrap();
    let rows = store.search("").await.unwrap();
    assert_eq!(rows.len(), 2);
    for (id, effective) in [(wave.id, Quality::Low), (mp3.id, Quality::Original)] {
        let row = rows.iter().find(|row| row.track.id == id).unwrap();
        assert_eq!(row.media.quality, effective);
        let generation = player.prepare_local_at(
            row.track.clone(),
            row.media.path.clone(),
            Duration::ZERO,
            false,
        );
        played(&mut status, generation, id).await;
        player.stop_with_position().await.unwrap();
    }
}
