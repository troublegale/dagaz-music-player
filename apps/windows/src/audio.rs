use crate::{
    ServerConnection,
    range_source::{RangeReader, retry_network},
};
use dagaz_protocol::{MediaDescriptor, Quality, Track};
use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
use std::{
    io::{BufReader, Read, Seek},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::{runtime::Handle, sync::watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioState {
    Loading,
    Playing,
    Paused,
    Waiting,
    Stopped,
    Failed,
}

#[derive(Clone, Debug)]
pub struct AudioStatus {
    pub track_id: Option<Uuid>,
    pub position: Duration,
    pub state: AudioState,
    pub error: Option<String>,
}

#[derive(Clone)]
struct TrackRequest {
    source: AudioInput,
    track: Track,
    quality: Quality,
}

#[derive(Clone)]
enum AudioInput {
    Online(
        Arc<ServerConnection>,
        Option<crate::downloads::OfflineStore>,
    ),
    Local(PathBuf),
}
trait AudioRead: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> AudioRead for T {}

type WarmBytes = (MediaDescriptor, Vec<u8>);
struct Warmup {
    track: (Uuid, i64, Quality),
    task: tokio::task::JoinHandle<Option<WarmBytes>>,
}
impl Drop for Warmup {
    fn drop(&mut self) {
        self.task.abort();
    }
}
enum Command {
    Prepare(
        Box<TrackRequest>,
        Duration,
        CancellationToken,
        Option<Warmup>,
    ),
    Play,
    Pause,
    Stop,
}

pub struct AudioPlayer {
    send: mpsc::Sender<Command>,
    active: Mutex<(CancellationToken, Option<TrackRequest>)>,
    paused: Arc<AtomicBool>,
    warmup: Mutex<Option<Warmup>>,
    runtime: Handle,
}

impl AudioPlayer {
    pub fn new(runtime: Handle) -> (Self, watch::Receiver<AudioStatus>) {
        let (send, commands) = mpsc::channel();
        let (status, receive) = watch::channel(AudioStatus {
            track_id: None,
            position: Duration::ZERO,
            state: AudioState::Stopped,
            error: None,
        });
        let paused = Arc::new(AtomicBool::new(false));
        let desired = paused.clone();
        let worker_runtime = runtime.clone();
        std::thread::spawn(move || run(worker_runtime, commands, status, desired));
        (
            Self {
                send,
                active: Mutex::new((CancellationToken::new(), None)),
                paused,
                warmup: Mutex::new(None),
                runtime,
            },
            receive,
        )
    }

    pub fn prepare(&self, connection: Arc<ServerConnection>, track: Track, quality: Quality) {
        self.prepare_cached(connection, track, quality, None);
    }
    pub fn prepare_local(&self, track: Track, path: PathBuf) {
        self.paused.store(false, Ordering::Relaxed);
        self.warmup.lock().expect("prefetch lock").take();
        self.start(
            TrackRequest {
                source: AudioInput::Local(path),
                track,
                quality: Quality::Original,
            },
            Duration::ZERO,
            None,
        );
    }
    pub fn prepare_cached(
        &self,
        connection: Arc<ServerConnection>,
        track: Track,
        quality: Quality,
        cache: Option<crate::downloads::OfflineStore>,
    ) {
        self.paused.store(false, Ordering::Relaxed);
        let warmup = self
            .warmup
            .lock()
            .expect("prefetch lock")
            .take()
            .filter(|warm| warm.track == (track.id, track.revision, quality));
        self.start(
            TrackRequest {
                source: AudioInput::Online(connection, cache),
                track,
                quality,
            },
            Duration::ZERO,
            warmup,
        );
    }
    fn start(&self, request: TrackRequest, position: Duration, warmup: Option<Warmup>) {
        let mut active = self.active.lock().expect("audio control lock");
        active.0.cancel();
        *active = (CancellationToken::new(), Some(request.clone()));
        let _ = self.send.send(Command::Prepare(
            Box::new(request),
            position,
            active.0.clone(),
            warmup,
        ));
    }
    pub fn prefetch(&self, connection: Arc<ServerConnection>, track: &Track, quality: Quality) {
        let (id, revision) = (track.id, track.revision);
        let task = self.runtime.spawn(async move {
            let media = connection.media(id, revision, quality).await.ok()?;
            let bytes = connection
                .audio_range(&media, 0, crate::range_source::RANGE_BYTES)
                .await
                .ok()?;
            Some((media, bytes))
        });
        *self.warmup.lock().expect("prefetch lock") = Some(Warmup {
            track: (id, revision, quality),
            task,
        });
    }
    pub fn play(&self) {
        self.paused.store(false, Ordering::Relaxed);
        let _ = self.send.send(Command::Play);
    }
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
        let _ = self.send.send(Command::Pause);
    }
    pub fn pause_requested(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
    pub fn stop(&self) {
        let mut active = self.active.lock().expect("audio control lock");
        active.0.cancel();
        active.1 = None;
        self.warmup.lock().expect("prefetch lock").take();
        let _ = self.send.send(Command::Stop);
    }
    pub fn seek(&self, position: Duration) {
        let request = self.active.lock().expect("audio control lock").1.clone();
        if let Some(request) = request {
            let duration = Duration::from_millis(request.track.duration_ms.max(0) as u64);
            self.start(
                request,
                position.min(duration.saturating_sub(Duration::from_millis(1))),
                None,
            );
        }
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(
    runtime: Handle,
    commands: mpsc::Receiver<Command>,
    status: watch::Sender<AudioStatus>,
    paused: Arc<AtomicBool>,
) {
    let mut device = None;
    let mut player = None;
    let mut active = None;
    loop {
        match commands.recv_timeout(Duration::from_millis(100)) {
            Ok(Command::Prepare(request, offset, cancel, mut warmup)) => {
                let TrackRequest {
                    source,
                    track,
                    quality,
                } = *request;
                if cancel.is_cancelled() {
                    continue;
                }
                if let Some(previous) = player.take() {
                    drop(previous);
                }
                status.send_replace(AudioStatus {
                    track_id: Some(track.id),
                    position: offset,
                    state: AudioState::Loading,
                    error: None,
                });
                let waiting = Arc::new(AtomicBool::new(false));
                let failed = Arc::new(AtomicBool::new(false));
                let result = (|| -> Result<Player, Box<dyn std::error::Error>> {
                    let (reader, length): (Box<dyn AudioRead>, u64) = match source {
                        AudioInput::Local(path) => {
                            let file = std::fs::File::open(path)?;
                            let length = file.metadata()?.len();
                            (Box::new(file), length)
                        }
                        AudioInput::Online(connection, cache) => {
                            let prepared = warmup
                                .as_mut()
                                .filter(|warm| warm.task.is_finished())
                                .and_then(|warm| runtime.block_on(&mut warm.task).ok().flatten());
                            drop(warmup.take());
                            let (media, initial) = if let Some((media, bytes)) = prepared {
                                (media, Some(bytes))
                            } else {
                                let media = runtime.block_on(async {
                                    tokio::select! {
                                        _ = cancel.cancelled() => Err(crate::ClientError::MediaGone),
                                        result = retry_network(|| async {
                                            let result = connection.media(track.id, track.revision, quality).await;
                                            if let Err(error @ (crate::ClientError::Preparing | crate::ClientError::ServerUnavailable | crate::ClientError::RateLimited)) = &result {
                                                status.send_modify(|current| { current.state = AudioState::Waiting; current.error = Some(error.to_string()); });
                                            }
                                            result
                                        }) => result
                                    }
                                })?;
                                (media, None)
                            };
                            let length = media.byte_length as u64;
                            let mut reader = RangeReader::new(
                                connection,
                                media,
                                runtime.clone(),
                                cancel.clone(),
                                waiting.clone(),
                                failed.clone(),
                            );
                            if let Some(bytes) = initial {
                                reader.prime(bytes);
                            }
                            if let Some(cache) = cache {
                                reader.set_cache(cache);
                            }
                            (Box::new(reader), length)
                        }
                    };
                    let mut decoder = Decoder::builder()
                        .with_data(BufReader::new(reader))
                        .with_byte_len(length)
                        .with_seekable(true)
                        .build()?;
                    if !offset.is_zero() {
                        decoder.try_seek(offset)?;
                    }
                    if device.is_none() {
                        device = Some(DeviceSinkBuilder::open_default_sink()?);
                    }
                    let next = Player::connect_new(
                        device.as_ref().expect("audio device initialized").mixer(),
                    );
                    if paused.load(Ordering::Relaxed) {
                        next.pause();
                    }
                    next.append(decoder);
                    Ok(next)
                })();
                if cancel.is_cancelled() {
                    continue;
                }
                match result {
                    Ok(next) => {
                        player = Some(next);
                        active = Some((cancel, waiting, failed, offset));
                        status.send_modify(|current| current.error = None);
                    }
                    Err(error) => {
                        active = None;
                        status.send_modify(|current| {
                            current.state = AudioState::Failed;
                            current.error = Some(error.to_string());
                        });
                    }
                }
            }
            Ok(Command::Pause) => {
                if let Some(player) = &player {
                    player.pause();
                }
            }
            Ok(Command::Play) => {
                if let Some(player) = &player {
                    player.play();
                }
            }
            Ok(Command::Stop) => {
                player = None;
                active = None;
                status.send_replace(AudioStatus {
                    track_id: None,
                    position: Duration::ZERO,
                    state: AudioState::Stopped,
                    error: None,
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let (Some(player), Some((cancel, waiting, failed, offset))) = (&player, &active) {
            if cancel.is_cancelled() {
                continue;
            }
            let state = if failed.load(Ordering::Relaxed) {
                AudioState::Failed
            } else if player.empty() {
                AudioState::Stopped
            } else if player.is_paused() {
                AudioState::Paused
            } else if waiting.load(Ordering::Relaxed) {
                AudioState::Waiting
            } else {
                AudioState::Playing
            };
            status.send_if_modified(|current| {
                let position = *offset + player.get_pos();
                if current.state == state && current.position == position {
                    return false;
                }
                current.state = state;
                current.position = position;
                if state == AudioState::Failed {
                    current.error = Some("Сервер не подтвердил версию аудио.".into());
                }
                true
            });
        }
    }
}
