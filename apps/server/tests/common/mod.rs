use dagaz_protocol::{PairRequest, PairResponse, Platform};
pub mod audio;
use dagaz_server::{Config, create_s3, open_database, open_state, router, run_jobs};
use sqlx::SqlitePool;
use std::{net::SocketAddr, path::PathBuf};
use tokio::{sync::oneshot, task::JoinHandle};

pub struct TestServer {
    pub url: String,
    pub http: reqwest::Client,
    pub token: String,
    pub config: Config,
    pub db: SqlitePool,
    pub s3: aws_sdk_s3::Client,
    task: Option<JoinHandle<()>>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<Result<(), dagaz_server::AppError>>>,
    worker_stop: Option<tokio::sync::watch::Sender<bool>>,
    _directory: tempfile::TempDir,
}

impl TestServer {
    pub async fn spawn() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let secrets = std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/.env.test"),
        )
        .expect("run experiments/storage/run.ps1 once to initialize isolated RustFS credentials");
        let value = |name: &str| {
            std::env::var(name)
                .ok()
                .or_else(|| {
                    secrets
                        .lines()
                        .filter_map(|line| line.split_once('='))
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| value.to_owned())
                })
                .expect("missing test S3 setting")
        };
        let endpoint = std::env::var("DAGAZ_TEST_S3_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:19000".into());
        assert!(
            endpoint.starts_with("http://127.0.0.1:"),
            "tests require isolated loopback S3"
        );
        let config = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: directory.path().to_owned(),
            s3_endpoint: endpoint,
            s3_bucket: format!("dagaz-auth-{}", uuid::Uuid::new_v4()),
            s3_access_key: value("DAGAZ_TEST_S3_ACCESS_KEY"),
            s3_secret_key: value("DAGAZ_TEST_S3_SECRET_KEY"),
            max_upload_bytes: 8 * 1024 * 1024 * 1024,
            min_free_bytes: 128 * 1024 * 1024,
            ffmpeg_path: media_tool("ffmpeg"),
            ffprobe_path: media_tool("ffprobe"),
            media_timeout: std::time::Duration::from_secs(30),
        };
        let s3 = create_s3(&config).unwrap();
        s3.create_bucket()
            .bucket(&config.s3_bucket)
            .send()
            .await
            .unwrap();
        let db = open_database(&config).await.unwrap();
        let mut server = Self {
            url: String::new(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap(),
            token: String::new(),
            config,
            db,
            s3,
            task: None,
            stop: None,
            worker: None,
            worker_stop: None,
            _directory: directory,
        };
        server.start_http(std::convert::identity).await;
        let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
        let response = server
            .http
            .post(format!("{}/api/v1/pair", server.url))
            .json(&PairRequest {
                pairing_code: code,
                device_name: "Bootstrap".into(),
                platform: Platform::Windows,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        server.token = response.json::<PairResponse>().await.unwrap().token;
        server
    }
    async fn start_http(&mut self, wrap: impl FnOnce(axum::Router) -> axum::Router) {
        let state = open_state(self.config.clone(), self.db.clone(), self.s3.clone())
            .await
            .unwrap();
        let app = wrap(router(state.clone()));
        let (worker_stop, worker_shutdown) = tokio::sync::watch::channel(false);
        self.worker_stop = Some(worker_stop);
        self.worker = Some(tokio::spawn(run_jobs(state, worker_shutdown)));
        let listener = tokio::net::TcpListener::bind(self.config.listen)
            .await
            .unwrap();
        self.url = format!("http://{}", listener.local_addr().unwrap());
        let (send, receive) = oneshot::channel();
        self.stop = Some(send);
        self.task = Some(tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = receive.await;
            })
            .await
            .unwrap();
        }));
    }
    async fn stop_http(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap();
        }
        self.pause_jobs().await;
    }
    pub async fn pause_jobs(&mut self) {
        if let Some(stop) = self.worker_stop.take() {
            let _ = stop.send(true);
        }
        if let Some(worker) = self.worker.take() {
            tokio::time::timeout(std::time::Duration::from_secs(30), worker)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }
    #[allow(dead_code)] // Only the metadata crash-recovery integration test injects a worker failure.
    pub async fn expect_job_worker_failure(&mut self) {
        let worker = self.worker.take().expect("worker must be running");
        let error = tokio::time::timeout(std::time::Duration::from_secs(20), worker)
            .await
            .unwrap()
            .unwrap()
            .expect_err("worker should fail at injected database error");
        assert_eq!(error.to_string(), "Database operation failed");
        self.worker_stop.take();
    }
    pub async fn restart(&mut self) {
        self.restart_with_router(std::convert::identity).await;
    }
    pub async fn restart_with_router(&mut self, wrap: impl FnOnce(axum::Router) -> axum::Router) {
        self.stop_http().await;
        self.db.close().await;
        self.db = open_database(&self.config).await.unwrap();
        self.start_http(wrap).await;
    }
    pub async fn finish(mut self) {
        self.stop_http().await;
        self.db.close().await;
        loop {
            let objects = self
                .s3
                .list_objects_v2()
                .bucket(&self.config.s3_bucket)
                .send()
                .await
                .unwrap();
            if objects.contents().is_empty() {
                break;
            }
            for object in objects.contents() {
                self.s3
                    .delete_object()
                    .bucket(&self.config.s3_bucket)
                    .key(object.key().unwrap())
                    .send()
                    .await
                    .unwrap();
            }
        }
        self.s3
            .delete_bucket()
            .bucket(&self.config.s3_bucket)
            .send()
            .await
            .unwrap();
    }
}
impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

fn media_tool(name: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(format!("DAGAZ_TEST_{}", name.to_ascii_uppercase())) {
        return PathBuf::from(path);
    }
    if cfg!(windows) {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tools/ffmpeg/ffmpeg-9.1-essentials_build/bin")
            .join(format!("{name}.exe"))
    } else {
        PathBuf::from(name)
    }
}
