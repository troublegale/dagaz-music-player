use super::TestServer;
use axum::{
    Router,
    extract::Request,
    http::{Method, StatusCode},
    middleware::Next,
    response::IntoResponse,
};
use dagaz_protocol::{
    Job, JobStatus, ManifestCreate, MetadataPatch, Patch, Quality, SelectionKind, TrackRevision,
};
use dagaz_windows::{
    ServerConnection, UploadDraft,
    downloads::{DownloadMode, OfflineStore},
};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ARTIST: &str = "Правка Windows";
const ANDROID_ARTIST: &str = "Правка Android";

struct PairGate {
    arrivals: AtomicUsize,
    barrier: Barrier,
}

impl Default for PairGate {
    fn default() -> Self {
        Self {
            arrivals: AtomicUsize::new(0),
            barrier: Barrier::new(2),
        }
    }
}

impl PairGate {
    async fn meet(&self) -> bool {
        self.arrivals.fetch_add(1, Ordering::Relaxed) >= 2
            || tokio::time::timeout(Duration::from_secs(8), self.barrier.wait())
                .await
                .is_ok()
    }
}

#[derive(Clone, Default)]
pub(super) struct CrossEditor {
    upload_ready: Arc<Notify>,
    uploads: Arc<PairGate>,
    completions: Arc<PairGate>,
    edits: Arc<PairGate>,
}

impl CrossEditor {
    pub(super) fn wrap(&self, app: Router) -> Router {
        let editor = self.clone();
        app.layer(axum::middleware::from_fn(
            move |request: Request, next: Next| {
                let editor = editor.clone();
                async move {
                    let path = request.uri().path();
                    let gate = match *request.method() {
                        Method::PATCH if path.starts_with("/api/v1/uploads/") => {
                            editor.upload_ready.notify_one();
                            Some(&editor.uploads)
                        }
                        Method::POST
                            if path.starts_with("/api/v1/uploads/")
                                && path.ends_with("/complete") =>
                        {
                            Some(&editor.completions)
                        }
                        Method::POST if path == "/api/v1/tracks/metadata-batch" => {
                            Some(&editor.edits)
                        }
                        _ => None,
                    };
                    if let Some(gate) = gate
                        && !gate.meet().await
                    {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    next.run(request).await
                }
            },
        ))
    }

    pub(super) async fn run(
        &self,
        server: &TestServer,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let code = dagaz_server::new_pairing_code(&server.db).await?;
        let windows =
            ServerConnection::pair(server.url.parse()?, &code, "Windows concurrent editor").await?;
        let profile = tempfile::tempdir()?;
        let file = profile.path().join("high.mp3");
        let upload = async |fixture| -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
            std::fs::write(&file, super::common::audio::fixture(fixture))?;
            let job = UploadDraft::open(file.clone())
                .await?
                .send(&windows)
                .await?;
            assert!(matches!(job.status, JobStatus::Succeeded), "{job:?}");
            Ok(serde_json::from_value(
                job.result.expect("import result")["track_id"].clone(),
            )?)
        };

        tokio::time::timeout(Duration::from_secs(40), self.upload_ready.notified()).await?;
        let shared = upload("profiles/high.mp3").await?;
        let separate = upload("profiles/low.mp3").await?;
        assert_ne!(shared, separate);
        let shared = windows.track(shared).await?;
        let separate = windows.track(separate).await?;
        assert_eq!(shared.filename, separate.filename);

        let store = OfflineStore::open(profile.path(), windows.base_url().as_str()).await?;
        store
            .download(
                &windows,
                Uuid::new_v4(),
                &shared.filename,
                ManifestCreate {
                    kind: SelectionKind::Track,
                    id: shared.id,
                    quality: Quality::Original,
                },
                DownloadMode::Save,
                CancellationToken::new(),
            )
            .await?;
        let original = store.ready(shared.id).await?.expect("local original");

        let cover = profile.path().join("cover.png");
        std::fs::write(
            &cover,
            include_bytes!("../../../../fixtures/artwork/cover.png"),
        )?;
        let artwork = windows.upload_artwork(&cover).await?;
        let job = windows
            .edit_metadata(
                [&shared, &separate]
                    .into_iter()
                    .map(|track| TrackRevision {
                        track_id: track.id,
                        expected_revision: track.revision,
                    })
                    .collect(),
                MetadataPatch {
                    artist: Patch::Set(ARTIST.into()),
                    artwork_id: Patch::Set(artwork),
                    ..Default::default()
                },
                Uuid::new_v4(),
            )
            .await?;
        let winner = winner(&job);

        let phone = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let matches = windows.tracks(ANDROID_ARTIST, None, None, None).await?;
                if let Some(track) = matches
                    .items
                    .into_iter()
                    .find(|track| track.filename == "tone.flac")
                {
                    return Ok::<_, dagaz_windows::ClientError>(track);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        let shared_after = windows.track(shared.id).await?;
        assert_eq!(shared_after.revision, shared.revision + 1);
        assert_eq!(
            shared_after.artist.as_deref(),
            Some(if winner { ARTIST } else { ANDROID_ARTIST })
        );
        assert_ne!(phone.artwork_id, Some(artwork));
        assert_eq!(
            shared_after.artwork_id,
            if winner {
                Some(artwork)
            } else {
                phone.artwork_id
            }
        );
        let found = windows.tracks(ARTIST, None, None, None).await?;
        assert_eq!(found.items.len(), if winner { 2 } else { 1 });
        assert!(
            found
                .items
                .iter()
                .any(|track| track.id == separate.id && track.artwork_id == Some(artwork))
        );
        assert_eq!(windows.tracks("", None, None, None).await?.items.len(), 3);

        store.sync(&windows).await?;
        let updated = store
            .search(shared_after.artist.as_deref().unwrap())
            .await?;
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].track.revision, shared_after.revision);
        assert_eq!(updated[0].media.revision, original.revision);
        assert_eq!(updated[0].media.path, original.path);
        assert_eq!(updated[0].media.sha256, original.sha256);
        assert_eq!(
            format!("{:x}", Sha256::digest(std::fs::read(&original.path)?)),
            original.sha256
        );
        let cover = shared_after.artwork_id.expect("updated artwork");
        assert_eq!(
            store.cover(cover).await.as_deref(),
            Some(windows.cover_thumbnail(cover).await?.as_slice())
        );
        println!(
            "Concurrent editor verified three unique tracks, revision conflict, refreshed search and cover, and retained offline audio"
        );
        Ok(())
    }
}

fn winner(job: &Job) -> bool {
    match job.status {
        JobStatus::Succeeded => true,
        JobStatus::Partial => {
            assert_eq!(job.errors.len(), 1);
            assert_eq!(job.errors[0].code, "revision_conflict");
            false
        }
        _ => panic!("Invalid concurrent edit result: {job:?}"),
    }
}
