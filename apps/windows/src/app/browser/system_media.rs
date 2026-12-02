use super::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
};

pub(super) struct SystemMedia {
    controls: MediaControls,
    pub(super) events: mpsc::Receiver<MediaControlEvent>,
    track: Option<Uuid>,
}

impl SystemMedia {
    pub(super) fn new(window: &Window) -> Option<Self> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return None;
        };
        let mut controls = MediaControls::new(PlatformConfig {
            dbus_name: "dagaz",
            display_name: "Dagaz",
            hwnd: Some(handle.hwnd.get() as *mut std::ffi::c_void),
        })
        .ok()?;
        let (send, events) = mpsc::channel();
        controls
            .attach(move |event| {
                let _ = send.send(event);
            })
            .ok()?;
        controls.set_playback(MediaPlayback::Stopped).ok()?;
        Some(Self {
            controls,
            events,
            track: None,
        })
    }

    pub(super) fn publish(&mut self, status: &AudioStatus, track: Option<&Track>) {
        if status.track_id != self.track {
            self.track = status.track_id;
            let metadata = track.map_or_else(MediaMetadata::default, |track| MediaMetadata {
                title: Some(track.title.as_deref().unwrap_or(&track.filename)),
                artist: track.artist.as_deref(),
                album: track.album.as_deref(),
                duration: Some(Duration::from_millis(track.duration_ms.max(0) as u64)),
                ..Default::default()
            });
            let _ = self.controls.set_metadata(metadata);
        }
        let progress = Some(MediaPosition(status.position));
        let state = match status.state {
            AudioState::Playing => MediaPlayback::Playing { progress },
            AudioState::Paused | AudioState::Waiting | AudioState::Loading => {
                MediaPlayback::Paused { progress }
            }
            AudioState::Stopped | AudioState::Failed => MediaPlayback::Stopped,
        };
        let _ = self.controls.set_playback(state);
    }
}
