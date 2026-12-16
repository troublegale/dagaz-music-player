use dagaz_protocol::{PlaybackAction, PlaybackCommand, PlaybackState, QueueUpdate, Repeat};
use dagaz_windows::ServerConnection;
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time,
};
use uuid::Uuid;

pub async fn phone_link(upstream: SocketAddr, slow: bool) -> (SocketAddr, watch::Sender<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (link, mut online) = watch::channel(true);
    tokio::spawn(async move {
        let mut streams = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                state = online.changed() => {
                    if state.is_err() { break; }
                    if !*online.borrow() { streams.abort_all(); }
                }
                incoming = listener.accept() => {
                    let Ok((mut phone, _)) = incoming else { break; };
                    if *online.borrow() {
                        streams.spawn(async move {
                            let mut server = TcpStream::connect(upstream).await?;
                            if slow {
                                copy_slowly(&mut phone, &mut server).await
                            } else {
                                tokio::io::copy_bidirectional(&mut phone, &mut server).await?;
                                Ok(())
                            }
                        });
                    }
                }
                _ = streams.join_next(), if !streams.is_empty() => {}
            }
        }
    });
    (address, link)
}

async fn copy_slowly(phone: &mut TcpStream, server: &mut TcpStream) -> std::io::Result<()> {
    let (mut requests, mut replies) = phone.split();
    let (mut responses, mut upstream) = server.split();
    let send_requests = async {
        tokio::io::copy(&mut requests, &mut upstream).await?;
        upstream.shutdown().await
    };
    let send_responses = async {
        let mut bytes = [0; 8192];
        loop {
            let count = responses.read(&mut bytes).await?;
            if count == 0 {
                return replies.shutdown().await;
            }
            replies.write_all(&bytes[..count]).await?;
            time::sleep(Duration::from_millis(70)).await;
        }
    };
    tokio::try_join!(send_requests, send_responses)?;
    Ok(())
}

type MetroResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(super) async fn state_when(
    windows: &ServerConnection,
    deadline: Duration,
    ready: impl Fn(&PlaybackState) -> bool,
) -> MetroResult<PlaybackState> {
    time::timeout(deadline, async {
        loop {
            let state = windows.playback_state().await?;
            if ready(&state) {
                return Ok(state);
            }
            time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await?
}

pub async fn stream_recovery(
    observer: &ServerConnection,
    link: watch::Sender<bool>,
    track: Uuid,
) -> MetroResult<()> {
    let started = state_when(observer, Duration::from_secs(30), |state| {
        state.track_id == Some(track)
            && state.last_report_sequence > 0
            && !state.paused
            && state.position_ms >= 1_200
    })
    .await?;
    link.send(false)?;
    println!(
        "Stream recovery: first cut at reported position {}",
        started.position_ms
    );
    time::sleep(Duration::from_secs(14)).await;
    link.send(true)?;
    println!("Stream recovery: link restored after 14 seconds");
    let sought = state_when(observer, Duration::from_secs(55), |state| {
        state.epoch > started.epoch
            && state.owner_device_id == started.owner_device_id
            && state.track_id == Some(track)
            && state.last_report_sequence > 0
            && !state.paused
            && state.position_ms >= 33_000
    })
    .await?;
    link.send(false)?;
    println!(
        "Stream recovery: second cut for pause at reported position {}",
        sought.position_ms
    );
    time::sleep(Duration::from_secs(6)).await;
    link.send(true)?;
    std::future::pending::<MetroResult<()>>().await
}

pub async fn takeover(
    windows: &ServerConnection,
    link: Option<watch::Sender<bool>>,
    phone_track: Uuid,
    other_track: Uuid,
) -> MetroResult<()> {
    let phone = state_when(windows, Duration::from_secs(55), |state| {
        state
            .owner_device_id
            .is_some_and(|id| id != windows.device_id())
            && state.track_id == Some(phone_track)
            && !state.paused
            && state.last_report_sequence > 0
            && state.position_ms >= 5000
    })
    .await?;
    let phone_id = phone.owner_device_id.unwrap();
    if let Some(link) = &link {
        link.send(false)?;
    } else {
        println!("Metro Wi-Fi: Android playing, ready for Wi-Fi to turn off");
    }
    let disconnect_deadline = if link.is_some() { 8 } else { 75 };
    time::timeout(Duration::from_secs(disconnect_deadline), async {
        loop {
            if windows
                .playback_devices()
                .await?
                .iter()
                .any(|device| device.id == phone_id && !device.online)
            {
                return Ok::<(), dagaz_windows::ClientError>(());
            }
            time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await??;
    let queue = QueueUpdate {
        queue: vec![other_track, phone_track, other_track],
        play_order: vec![2, 0, 1],
        queue_index: Some(2),
        position_ms: 1000,
        repeat: Repeat::All,
        shuffle_seed: Some(73),
    };
    let started = windows
        .playback_command(&PlaybackCommand {
            operation_id: Uuid::new_v4(),
            expected_epoch: phone.epoch,
            action: PlaybackAction::PlayHere(queue),
        })
        .await?;
    let playing = state_when(windows, Duration::from_secs(10), |state| {
        state.owner_device_id == Some(windows.device_id())
            && state.epoch == started.epoch
            && !state.paused
            && state.last_report_sequence > 0
            && state.position_ms > 1000
    })
    .await?;
    println!(
        "Metro: Android disconnected at epoch {} position {}, Windows started epoch {} position {}",
        phone.epoch, phone.position_ms, playing.epoch, playing.position_ms
    );
    if let Some(link) = &link {
        time::sleep(Duration::from_secs(3)).await;
        link.send(true)?;
    } else {
        println!("Metro Wi-Fi: Windows playing, ready for Wi-Fi to return");
    }
    // Keep the link open until the test process verifies reconnection.
    std::future::pending::<MetroResult<()>>().await
}
