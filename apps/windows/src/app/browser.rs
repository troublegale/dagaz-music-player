use super::*;
use dagaz_protocol::{PlaybackAction, Playlist, Quality, QueueUpdate, Repeat, Track};
use dagaz_windows::audio::{AudioPlayer, AudioState, AudioStatus};
use gpui_kit::component::input::{InputEvent, InputState};
use tokio::sync::watch;
use uuid::Uuid;
mod coordinated;
mod management;
mod offline;
mod system_media;
use dagaz_protocol::SelectionKind;
use management::Management;
use offline::OfflineView;
use souvlaki::MediaControlEvent;
use system_media::SystemMedia;

#[derive(Clone, Copy, PartialEq)]
enum Section {
    Tracks,
    Albums,
    Artists,
    Playlists,
    Offline,
    Album(Uuid),
    Artist(Uuid),
}

struct Group {
    id: Uuid,
    name: String,
}
enum Rows {
    Tracks(Vec<Track>),
    Groups(Vec<Group>),
    Playlists(Vec<Playlist>),
}

pub(super) struct Browser {
    search: Entity<InputState>,
    submitted_query: String,
    section: Section,
    displayed_section: Section,
    queue_request: u64,
    tracks: Vec<Track>,
    groups: Vec<Group>,
    cursor: Option<String>,
    loading: bool,
    request: u64,
    message: String,
    management: Management,
    offline: OfflineView,
    coordinated: coordinated::Coordinated,
    playlists: Vec<Playlist>,
    covers: std::collections::BTreeMap<Uuid, Option<Arc<Image>>>,
    cover_pending: std::collections::HashSet<Uuid>,
    quality: Quality,
    queue: Vec<Track>,
    order: Vec<usize>,
    index: usize,
    repeat: Repeat,
    seed: Option<i64>,
    pub(super) player: AudioPlayer,
    status: watch::Receiver<AudioStatus>,
    was_playing: bool,
    system_media: Option<SystemMedia>,
}

impl Browser {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<Dagaz>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Трек, альбом или исполнитель"));
        cx.subscribe_in(&search, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                if this.browser.section != Section::Offline {
                    this.browser.section = Section::Tracks;
                }
                this.load_library(false, cx);
            }
        })
        .detach();
        let (player, status) = AudioPlayer::new(runtime);
        Self {
            search,
            submitted_query: String::new(),
            section: Section::Tracks,
            displayed_section: Section::Tracks,
            queue_request: 0,
            tracks: vec![],
            groups: vec![],
            cursor: None,
            loading: false,
            request: 0,
            message: String::new(),
            management: Management::new(window, cx),
            offline: OfflineView::default(),
            coordinated: coordinated::Coordinated::default(),
            playlists: vec![],
            covers: Default::default(),
            cover_pending: Default::default(),
            quality: Quality::Original,
            queue: vec![],
            order: vec![],
            index: 0,
            repeat: Repeat::Off,
            seed: None,
            player,
            status,
            was_playing: false,
            system_media: SystemMedia::new(window),
        }
    }
    pub(super) fn reset(&mut self) {
        self.player.stop();
        self.request += 1;
        self.section = Section::Tracks;
        self.tracks.clear();
        self.groups.clear();
        self.queue.clear();
        self.order.clear();
        self.submitted_query.clear();
        self.index = 0;
        self.message.clear();
        self.cursor = None;
        self.loading = false;
        self.management.reset();
        self.offline = OfflineView::default();
        self.coordinated = coordinated::Coordinated::default();
        self.playlists.clear();
        self.covers.clear();
        self.cover_pending.clear();
        self.was_playing = false;
    }
    fn reorder(&mut self) {
        let previous = self.order.get(self.index).copied();
        self.order = play_order(self.queue.len(), self.seed);
        self.index = previous
            .and_then(|previous| self.order.iter().position(|&index| index == previous))
            .unwrap_or(0);
    }
}

impl Dagaz {
    pub(super) fn load_library(&mut self, append: bool, cx: &mut Context<Self>) {
        if self.browser.section == Section::Offline {
            self.load_saved(self.browser.offline.group, cx);
            return;
        }
        let Some(connection) = self.connection.clone() else {
            return;
        };
        if append && (self.browser.loading || self.browser.cursor.is_none()) {
            return;
        }
        let cursor = append.then(|| self.browser.cursor.clone()).flatten();
        let section = self.browser.section;
        if !append {
            self.browser.submitted_query = if section == Section::Tracks {
                self.browser.search.read(cx).value().trim().to_owned()
            } else {
                String::new()
            };
        }
        let query = self.browser.submitted_query.clone();
        self.browser.loading = true;
        self.browser.request += 1;
        let request = self.browser.request;
        if !append {
            self.browser.cursor = None;
        }
        cx.notify();
        let task = self.runtime.spawn(async move {
            let cursor = cursor.as_deref();
            match section {
                Section::Playlists => {
                    let page = connection.playlists(cursor).await?;
                    Ok((Rows::Playlists(page.items), page.next_cursor))
                }
                Section::Albums => {
                    let page = connection.albums(cursor).await?;
                    Ok((
                        Rows::Groups(
                            page.items
                                .into_iter()
                                .map(|album| Group {
                                    id: album.id,
                                    name: album.name,
                                })
                                .collect(),
                        ),
                        page.next_cursor,
                    ))
                }
                Section::Artists => {
                    let page = connection.artists(cursor).await?;
                    Ok((
                        Rows::Groups(
                            page.items
                                .into_iter()
                                .map(|artist| Group {
                                    id: artist.id,
                                    name: artist.name,
                                })
                                .collect(),
                        ),
                        page.next_cursor,
                    ))
                }
                _ => {
                    let album = if let Section::Album(id) = section {
                        Some(id)
                    } else {
                        None
                    };
                    let artist = if let Section::Artist(id) = section {
                        Some(id)
                    } else {
                        None
                    };
                    let page = connection.tracks(&query, cursor, album, artist).await?;
                    Ok::<_, ClientError>((Rows::Tracks(page.items), page.next_cursor))
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::ServerUnavailable));
            let _ = this.update(cx, |this, cx| {
                if this.browser.request != request {
                    return;
                }
                this.browser.loading = false;
                match result {
                    Ok((rows, cursor)) => {
                        this.library_reachable(true);
                        this.browser.message.clear();
                        this.browser.cursor = cursor;
                        if !append {
                            this.browser.tracks.clear();
                            this.browser.groups.clear();
                            this.browser.playlists.clear();
                            this.browser.displayed_section = section;
                        }
                        match rows {
                            Rows::Tracks(rows) => this.browser.tracks.extend(rows),
                            Rows::Groups(rows) => this.browser.groups.extend(rows),
                            Rows::Playlists(rows) => this.browser.playlists.extend(rows),
                        }
                    }
                    Err(error) => {
                        if matches!(
                            error,
                            ClientError::ServerUnavailable | ClientError::PairingRequired
                        ) {
                            this.library_reachable(false);
                            if !append
                                && this.browser.tracks.is_empty()
                                && this.browser.groups.is_empty()
                                && this.browser.playlists.is_empty()
                            {
                                this.select_offline(cx);
                            }
                        }
                        this.browser.message = error.to_string();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_track(&mut self, track: usize, cx: &mut Context<Self>) {
        self.browser.queue_request += 1;
        self.play_tracks(self.browser.tracks.clone(), track, cx);
    }

    fn play_tracks(&mut self, tracks: Vec<Track>, index: usize, cx: &mut Context<Self>) {
        let queue = QueueUpdate {
            queue: tracks.iter().map(|track| track.id).collect(),
            play_order: play_order(tracks.len(), self.browser.seed),
            queue_index: Some(index),
            position_ms: 0,
            repeat: self.browser.repeat,
            shuffle_seed: self.browser.seed,
        };
        self.remember_tracks(&tracks);
        if self.remote_action(PlaybackAction::PlayHere(queue), cx) {
            return;
        }
        self.browser.queue = tracks;
        self.browser.order.clear();
        self.browser.reorder();
        self.browser.index = self
            .browser
            .order
            .iter()
            .position(|&entry| entry == index)
            .unwrap_or(0);
        self.play_queue(cx);
    }

    fn queue_update(&self, position_ms: i64) -> QueueUpdate {
        QueueUpdate {
            queue: self.browser.queue.iter().map(|track| track.id).collect(),
            play_order: self.browser.order.clone(),
            queue_index: self.browser.order.get(self.browser.index).copied(),
            position_ms,
            repeat: self.browser.repeat,
            shuffle_seed: self.browser.seed,
        }
    }
    fn play_queue(&mut self, cx: &mut Context<Self>) {
        if let Some(track) = self
            .browser
            .order
            .get(self.browser.index)
            .and_then(|&index| self.browser.queue.get(index))
        {
            self.browser.was_playing = false;
            if let Some(saved) = self.browser.offline.rows.get(&track.id) {
                self.browser
                    .player
                    .prepare_local(track.clone(), saved.media.path.clone());
            } else if let Some(connection) = &self.connection {
                self.browser.player.prepare_cached(
                    connection.clone(),
                    track.clone(),
                    self.browser.quality,
                    self.browser.offline.store.clone(),
                );
            }
            let next = self.browser.order.get(self.browser.index + 1).or_else(|| {
                (self.browser.repeat == Repeat::All)
                    .then(|| self.browser.order.first())
                    .flatten()
            });
            if let Some(next) = next.and_then(|&index| self.browser.queue.get(index))
                && let Some(connection) = &self.connection
                && self.browser.section != Section::Offline
                && !self.browser.offline.rows.contains_key(&next.id)
            {
                self.browser
                    .player
                    .prefetch(connection.clone(), next, self.browser.quality);
            }
            cx.notify();
        }
    }
    fn play_playlist(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let device = connection.device_id();
        self.browser.queue_request += 1;
        let request = self.browser.queue_request;
        let task = self
            .runtime
            .spawn(async move { connection.playlist_tracks(id).await });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::ServerUnavailable));
            let _ = this.update(cx, |this, cx| {
                if this.browser.queue_request != request
                    || this
                        .connection
                        .as_ref()
                        .is_none_or(|connection| connection.device_id() != device)
                {
                    return;
                }
                match result {
                    Ok((_, tracks)) if !tracks.is_empty() => {
                        let first = play_order(tracks.len(), this.browser.seed)[0];
                        this.play_tracks(tracks, first, cx);
                    }
                    Ok(_) => this.browser.message = "В плейлисте пока нет треков.".into(),
                    Err(error) => this.browser.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn next_track(&mut self, cx: &mut Context<Self>) {
        if self.remote_action(PlaybackAction::Next, cx) {
            return;
        }
        if self.browser.index + 1 < self.browser.order.len() {
            self.browser.index += 1;
        } else if self.browser.repeat == Repeat::All {
            self.browser.index = 0;
        } else {
            return;
        }
        self.play_queue(cx);
    }
    fn play_requested(&mut self, cx: &mut Context<Self>) {
        if self.remote_action(PlaybackAction::Resume, cx) {
            return;
        }
        let state = self.browser.status.borrow().state;
        if matches!(state, AudioState::Stopped | AudioState::Failed) {
            self.play_queue(cx);
        } else {
            self.browser.player.play();
        }
        cx.notify();
    }
    fn is_play_requested(&self) -> bool {
        if let Some(state) = self.transport_state() {
            return !state.paused;
        }
        self.local_play_requested()
    }
    fn local_play_requested(&self) -> bool {
        !self.browser.player.pause_requested()
            && matches!(
                self.browser.status.borrow().state,
                AudioState::Loading | AudioState::Playing | AudioState::Waiting
            )
    }
    fn toggle_player(&mut self, cx: &mut Context<Self>) {
        if self.is_play_requested() {
            self.pause_requested(cx);
        } else {
            self.play_requested(cx);
        }
    }
    fn pause_requested(&mut self, cx: &mut Context<Self>) {
        if !self.remote_action(PlaybackAction::Pause, cx) {
            self.browser.player.pause();
            cx.notify();
        }
    }
    fn stop_requested(&mut self, cx: &mut Context<Self>) {
        if !self.remote_action(PlaybackAction::Pause, cx) {
            self.browser.player.stop();
            cx.notify();
        }
    }
    fn previous_requested(&mut self, cx: &mut Context<Self>) {
        if !self.remote_action(PlaybackAction::Previous, cx) {
            self.browser.index = self.browser.index.saturating_sub(1);
            self.play_queue(cx);
        }
    }
    fn transport_position(&self) -> Duration {
        self.transport_state().map_or_else(
            || self.browser.status.borrow().position,
            |state| Duration::from_millis(state.position_ms as u64),
        )
    }
    fn seek_requested(&mut self, position: Duration, cx: &mut Context<Self>) {
        if !self.remote_action(
            PlaybackAction::Seek {
                position_ms: coordinated::milliseconds(position),
            },
            cx,
        ) {
            self.browser.player.seek(position);
        }
    }
    fn change_modes(&mut self, repeat: Repeat, seed: Option<i64>, cx: &mut Context<Self>) {
        let len = self
            .transport_state()
            .map_or(self.browser.queue.len(), |state| state.queue.len());
        let order = if let Some(state) = self
            .transport_state()
            .filter(|state| state.shuffle_seed == seed)
        {
            state.play_order.clone()
        } else {
            play_order(len, seed)
        };
        if !self.remote_action(
            PlaybackAction::SetModes {
                repeat,
                shuffle_seed: seed,
                play_order: order,
            },
            cx,
        ) {
            let shuffle_changed = self.browser.seed != seed;
            self.browser.repeat = repeat;
            self.browser.seed = seed;
            if shuffle_changed {
                self.browser.reorder();
            }
            cx.notify();
        }
    }
    pub(super) fn poll_player(&mut self, cx: &mut Context<Self>) {
        self.poll_upload(cx);
        self.poll_coordinated(cx);
        while let Some(event) = self
            .browser
            .system_media
            .as_ref()
            .and_then(|media| media.events.try_recv().ok())
        {
            match event {
                MediaControlEvent::Play => self.play_requested(cx),
                MediaControlEvent::Pause => self.pause_requested(cx),
                MediaControlEvent::Stop => self.stop_requested(cx),
                MediaControlEvent::Toggle => self.toggle_player(cx),
                MediaControlEvent::Next => self.next_track(cx),
                MediaControlEvent::Previous => self.previous_requested(cx),
                MediaControlEvent::SetPosition(position) => self.seek_requested(position.0, cx),
                _ => {}
            }
        }
        if !self.browser.status.has_changed().unwrap_or(false) {
            return;
        }
        let status = self.browser.status.borrow_and_update().clone();
        let track = status.track_id.and_then(|id| self.known_track(id));
        if let Some(media) = &mut self.browser.system_media {
            media.publish(&status, track.as_ref());
        }
        let ended = self.browser.was_playing
            && status.state == AudioState::Stopped
            && status.track_id.is_some();
        if status.state == AudioState::Playing {
            self.browser.was_playing = true;
        }
        if ended {
            self.browser.was_playing = false;
            if self.browser.repeat == Repeat::One {
                self.seek_requested(Duration::ZERO, cx);
            } else {
                self.next_track(cx);
            }
        }
        cx.notify();
    }

    #[inline(never)]
    pub(super) fn render_library(&self, cx: &mut Context<Self>) -> AnyElement {
        let status = self.browser.status.borrow().clone();
        let offline = self.browser.section == Section::Offline;
        let count =
            self.browser.tracks.len() + self.browser.groups.len() + self.browser.playlists.len();
        let list = if count == 0 {
            div()
                .flex_1()
                .min_h_0()
                .child(if self.browser.loading {
                    ""
                } else {
                    "Ничего не найдено"
                })
                .into_any_element()
        } else {
            uniform_list(
                "catalog-results",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                    range
                        .map(|index| this.catalog_row(index, cx))
                        .collect::<Vec<_>>()
                }),
            )
            .flex_1()
            .min_h_0()
            .into_any_element()
        };
        let more = self.browser.cursor.is_some().then(|| {
            Button::new("more")
                .label("Ещё")
                .disabled(self.browser.loading)
                .on_click(cx.listener(|this, _, _, cx| this.load_library(true, cx)))
        });
        let mut categories = div().flex().gap_2();
        for (index, (label, section)) in [
            ("Треки", Section::Tracks),
            ("Альбомы", Section::Albums),
            ("Исполнители", Section::Artists),
            ("Плейлисты", Section::Playlists),
        ]
        .into_iter()
        .enumerate()
        {
            categories = categories.child(Button::new(("section", index)).label(label).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.browser.section = section;
                    this.update_local_catalog(cx);
                    this.load_library(false, cx);
                }),
            ));
        }
        categories = categories.child(
            Button::new("downloaded")
                .label("Скачанное")
                .on_click(cx.listener(|this, _, _, cx| this.select_offline(cx))),
        );
        let mut quality = div().flex().items_center().gap_2().child("Качество");
        for (index, (label, profile)) in [
            ("Оригинал", Quality::Original),
            ("Высокое", Quality::High),
            ("Низкое", Quality::Low),
        ]
        .into_iter()
        .enumerate()
        {
            let button = Button::new(("quality", index)).label(label);
            let button = if self.browser.quality == profile {
                button.primary()
            } else {
                button
            };
            quality = quality.child(button.on_click(cx.listener(move |this, _, _, cx| {
                this.browser.quality = profile;
                cx.notify();
            })));
        }
        div()
            .size_full()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if this.browser.section != Section::Offline {
                    this.upload_paths(paths.0.to_vec(), cx);
                }
            }))
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .bg(rgb(0x151b24))
            .text_color(rgb(0xe8edf3))
            .font_family("Segoe UI")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().text_2xl().text_color(rgb(0x9ce6c6)).child("◇ dagaz"))
                    .child(div().flex_1().child(Input::new(&self.browser.search)))
                    .child(Button::new("search").label("Найти").on_click(cx.listener(
                        |this, _, _, cx| {
                            if this.browser.section != Section::Offline {
                                this.browser.section = Section::Tracks;
                            }
                            this.load_library(false, cx);
                        },
                    )))
                    .child(
                        Button::new("settings")
                            .label("Сервер")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings = true;
                                cx.notify();
                            })),
                    ),
            )
            .child(categories)
            .children((!offline).then(|| self.management_actions(cx)))
            .children((!offline).then_some(quality))
            .child(self.offline_panel(cx))
            .child(self.render_devices(cx))
            .child(if self.browser.loading {
                "Загрузка библиотеки…".into()
            } else {
                self.browser.message.clone()
            })
            .children((!offline).then(|| self.management_panel(cx)))
            .child(list)
            .children(more)
            .child(self.transport(&status, cx))
            .into_any_element()
    }

    fn catalog_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let row = div()
            .h(px(38.))
            .flex()
            .items_center()
            .gap_2()
            .overflow_hidden();
        if let Some(track) = self.browser.tracks.get(index).cloned() {
            let label = format!(
                "{} · {}",
                track.title.as_ref().unwrap_or(&track.filename),
                track.artist.as_deref().unwrap_or("Неизвестный исполнитель")
            );
            let cover = track.artwork_id.and_then(|id| self.cover(id, cx));
            let offline = self.browser.displayed_section == Section::Offline;
            let badge = self.browser.offline.badge(track.id, Some(track.revision));
            return row
                .child(
                    div()
                        .size(px(30.))
                        .children(cover.map(|image| img(image).size_full().rounded_sm())),
                )
                .child(
                    Button::new(("track", index))
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| this.start_track(index, cx))),
                )
                .children(badge)
                .children(
                    offline
                        .then(|| self.remove_detached_button(track.id, index, cx))
                        .flatten(),
                )
                .children((!offline).then(|| {
                    self.offline_button(
                        SelectionKind::Track,
                        track.id,
                        track.title.as_ref().unwrap_or(&track.filename).clone(),
                        index,
                        cx,
                    )
                }))
                .children((!offline).then(|| self.track_actions(&track, cx)))
                .into_any_element();
        }
        let offset = index - self.browser.tracks.len();
        if let Some(group) = self.browser.groups.get(offset) {
            let section = if self.browser.displayed_section == Section::Albums {
                Section::Album(group.id)
            } else {
                Section::Artist(group.id)
            };
            return row
                .child(
                    Button::new(("group", index))
                        .label(group.name.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.browser.section = section;
                            this.load_library(false, cx);
                        })),
                )
                .children(matches!(section, Section::Album(_)).then(|| {
                    self.offline_button(
                        SelectionKind::Album,
                        group.id,
                        group.name.clone(),
                        index,
                        cx,
                    )
                }))
                .into_any_element();
        }
        if let Some(playlist) = self
            .browser
            .playlists
            .get(offset - self.browser.groups.len())
        {
            let id = playlist.id;
            return row
                .child(
                    Button::new(("playlist", index))
                        .disabled(!self.browser.management.ready())
                        .label(format!(
                            "{} · {} треков",
                            playlist.name, playlist.total_count
                        ))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_playlist(Some(id), window, cx)
                        })),
                )
                .child(
                    Button::new(("play-playlist", index))
                        .label("Играть")
                        .on_click(cx.listener(move |this, _, _, cx| this.play_playlist(id, cx))),
                )
                .child(self.offline_button(
                    SelectionKind::Playlist,
                    id,
                    playlist.name.clone(),
                    index,
                    cx,
                ))
                .into_any_element();
        }
        row.into_any_element()
    }

    fn cover(&mut self, id: Uuid, cx: &mut Context<Self>) -> Option<Arc<Image>> {
        if let Some(image) = self.browser.covers.get(&id) {
            return image.clone();
        }
        let connection = self.connection.clone()?;
        if self.browser.cover_pending.len() >= 4 || !self.browser.cover_pending.insert(id) {
            return None;
        }
        let device = connection.device_id();
        let store = self.browser.offline.store.clone();
        let offline = self.browser.section == Section::Offline;
        let task = self.runtime.spawn(async move {
            if let Some(store) = store
                && let Some(bytes) = store.cover(id).await
            {
                return Some(bytes);
            }
            if offline {
                return None;
            }
            connection.cover_thumbnail(id).await.ok()
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.device_id() != device)
                {
                    return;
                }
                this.browser.cover_pending.remove(&id);
                if this.browser.covers.len() >= 256 {
                    this.browser.covers.pop_first();
                }
                this.browser.covers.insert(
                    id,
                    result.map(|bytes| Arc::new(Image::from_bytes(ImageFormat::Png, bytes))),
                );
                cx.notify();
            });
        })
        .detach();
        None
    }

    #[inline(never)]
    fn transport(&self, status: &AudioStatus, cx: &mut Context<Self>) -> AnyElement {
        let remote = self.transport_state().filter(|state| {
            state.owner_device_id.is_some()
                && self
                    .connection
                    .as_ref()
                    .is_some_and(|connection| state.owner_device_id != Some(connection.device_id()))
        });
        let track = remote
            .and_then(|state| state.track_id)
            .or(status.track_id)
            .and_then(|id| self.known_track(id));
        let title = track
            .as_ref()
            .map(|track| track.title.as_ref().unwrap_or(&track.filename).as_str())
            .unwrap_or(if remote.is_some() {
                "Другое устройство"
            } else {
                "Выбери трек"
            });
        let state = match remote
            .map(|state| {
                if state.paused {
                    AudioState::Paused
                } else {
                    AudioState::Playing
                }
            })
            .unwrap_or(status.state)
        {
            AudioState::Loading => "Подготовка аудио",
            AudioState::Waiting => "Ожидаем сеть",
            AudioState::Playing => "Воспроизведение",
            AudioState::Paused => "Пауза",
            AudioState::Stopped => "Остановлено",
            AudioState::Failed => "Ошибка воспроизведения",
        };
        let seconds = remote.map_or(status.position.as_secs(), |state| {
            state.position_ms as u64 / 1000
        });
        let playing = self.is_play_requested();
        let repeat = match self.browser.repeat {
            Repeat::All => "Повтор очереди",
            Repeat::One => "Повтор трека",
            Repeat::Off => "Повтор",
        };
        let shuffle = if self.browser.seed.is_some() {
            "Случайный порядок"
        } else {
            "Перемешать"
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(format!(
                "{title} · {state} · {}:{:02}",
                seconds / 60,
                seconds % 60
            ))
            .child(status.error.clone().unwrap_or_default())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("play-pause")
                            .label(if playing {
                                "Пауза"
                            } else {
                                "Играть"
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_player(cx))),
                    )
                    .child(
                        Button::new("stop")
                            .label("Стоп")
                            .on_click(cx.listener(|this, _, _, cx| this.stop_requested(cx))),
                    )
                    .child(Button::new("rewind").label("−10 с").on_click(cx.listener(
                        |this, _, _, cx| {
                            let position = this.transport_position();
                            this.seek_requested(
                                position.saturating_sub(Duration::from_secs(10)),
                                cx,
                            );
                        },
                    )))
                    .child(Button::new("forward").label("+10 с").on_click(cx.listener(
                        |this, _, _, cx| {
                            let position = this.transport_position();
                            this.seek_requested(position + Duration::from_secs(10), cx);
                        },
                    )))
                    .child(
                        Button::new("prev")
                            .label("Предыдущий")
                            .on_click(cx.listener(|this, _, _, cx| this.previous_requested(cx))),
                    )
                    .child(
                        Button::new("next")
                            .label("Следующий")
                            .on_click(cx.listener(|this, _, _, cx| this.next_track(cx))),
                    )
                    .child(Button::new("repeat").label(repeat).on_click(cx.listener(
                        |this, _, _, cx| {
                            let repeat = match this.browser.repeat {
                                Repeat::Off => Repeat::All,
                                Repeat::All => Repeat::One,
                                Repeat::One => Repeat::Off,
                            };
                            this.change_modes(repeat, this.browser.seed, cx);
                        },
                    )))
                    .child(Button::new("shuffle").label(shuffle).on_click(cx.listener(
                        |this, _, _, cx| {
                            let seed = if this.browser.seed.is_none() {
                                Some(Uuid::new_v4().as_u128() as i64)
                            } else {
                                None
                            };
                            this.change_modes(this.browser.repeat, seed, cx);
                        },
                    ))),
            )
            .into_any_element()
    }
}

fn play_order(length: usize, seed: Option<i64>) -> Vec<usize> {
    use sha2::{Digest, Sha256};
    let mut order: Vec<_> = (0..length).collect();
    if let Some(seed) = seed {
        let bytes = seed.to_le_bytes();
        order.sort_by_cached_key(|index| {
            Sha256::new()
                .chain_update(bytes)
                .chain_update(index.to_le_bytes())
                .finalize()
        });
    }
    order
}
