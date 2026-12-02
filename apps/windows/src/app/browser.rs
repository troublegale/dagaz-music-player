use super::*;
use dagaz_protocol::{JobStatus, Quality, Track};
use dagaz_windows::{
    UploadDraft,
    audio::{AudioPlayer, AudioState, AudioStatus},
};
use gpui_kit::component::input::{InputEvent, InputState};
use tokio::sync::watch;
use uuid::Uuid;
mod system_media;
use souvlaki::MediaControlEvent;
use system_media::SystemMedia;

#[derive(Clone, Copy, PartialEq)]
enum Section {
    Tracks,
    Albums,
    Artists,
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
}

pub(super) struct Browser {
    search: Entity<InputState>,
    submitted_query: String,
    section: Section,
    tracks: Vec<Track>,
    groups: Vec<Group>,
    cursor: Option<String>,
    loading: bool,
    request: u64,
    message: String,
    upload: Option<UploadDraft>,
    uploading: bool,
    quality: Quality,
    queue: Vec<Track>,
    order: Vec<usize>,
    index: usize,
    repeat: bool,
    seed: Option<Uuid>,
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
                this.browser.section = Section::Tracks;
                this.load_library(false, cx);
            }
        })
        .detach();
        let (player, status) = AudioPlayer::new(runtime);
        Self {
            search,
            submitted_query: String::new(),
            section: Section::Tracks,
            tracks: vec![],
            groups: vec![],
            cursor: None,
            loading: false,
            request: 0,
            message: String::new(),
            upload: None,
            uploading: false,
            quality: Quality::Original,
            queue: vec![],
            order: vec![],
            index: 0,
            repeat: false,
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
        self.upload = None;
        self.uploading = false;
        self.was_playing = false;
    }
    fn reorder(&mut self) {
        use sha2::{Digest, Sha256};
        let previous = self.order.get(self.index).copied();
        self.order = (0..self.queue.len()).collect();
        if let Some(seed) = self.seed {
            self.order.sort_by_cached_key(|index| {
                Sha256::new()
                    .chain_update(seed.as_bytes())
                    .chain_update(index.to_le_bytes())
                    .finalize()
            });
        }
        self.index = previous
            .and_then(|previous| self.order.iter().position(|&index| index == previous))
            .unwrap_or(0);
    }
}

impl Dagaz {
    pub(super) fn load_library(&mut self, append: bool, cx: &mut Context<Self>) {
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
            self.browser.tracks.clear();
            self.browser.groups.clear();
            self.browser.cursor = None;
        }
        cx.notify();
        let task = self.runtime.spawn(async move {
            let cursor = cursor.as_deref();
            match section {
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
                        this.browser.cursor = cursor;
                        match rows {
                            Rows::Tracks(rows) => this.browser.tracks.extend(rows),
                            Rows::Groups(rows) => this.browser.groups.extend(rows),
                        }
                    }
                    Err(error) => this.browser.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_track(&mut self, track: usize, cx: &mut Context<Self>) {
        self.browser.queue = self.browser.tracks.clone();
        self.browser.order.clear();
        self.browser.reorder();
        self.browser.index = self
            .browser
            .order
            .iter()
            .position(|&index| index == track)
            .unwrap_or(0);
        self.play_queue(cx);
    }
    fn play_queue(&mut self, cx: &mut Context<Self>) {
        if let Some(connection) = &self.connection
            && let Some(track) = self
                .browser
                .order
                .get(self.browser.index)
                .and_then(|&index| self.browser.queue.get(index))
        {
            self.browser.was_playing = false;
            self.browser
                .player
                .prepare(connection.clone(), track.clone(), self.browser.quality);
            let next = self.browser.order.get(self.browser.index + 1).or_else(|| {
                self.browser
                    .repeat
                    .then(|| self.browser.order.first())
                    .flatten()
            });
            if let Some(next) = next.and_then(|&index| self.browser.queue.get(index)) {
                self.browser
                    .player
                    .prefetch(connection.clone(), next, self.browser.quality);
            }
            cx.notify();
        }
    }
    fn next_track(&mut self, cx: &mut Context<Self>) {
        if self.browser.index + 1 < self.browser.order.len() {
            self.browser.index += 1;
        } else if self.browser.repeat {
            self.browser.index = 0;
        } else {
            return;
        }
        self.play_queue(cx);
    }
    fn play_requested(&mut self, cx: &mut Context<Self>) {
        let state = self.browser.status.borrow().state;
        if matches!(state, AudioState::Stopped | AudioState::Failed) {
            self.play_queue(cx);
        } else {
            self.browser.player.play();
        }
        cx.notify();
    }
    fn is_play_requested(&self) -> bool {
        !self.browser.player.pause_requested()
            && matches!(
                self.browser.status.borrow().state,
                AudioState::Loading | AudioState::Playing | AudioState::Waiting
            )
    }
    fn toggle_player(&mut self, cx: &mut Context<Self>) {
        if self.is_play_requested() {
            self.browser.player.pause();
            cx.notify();
        } else {
            self.play_requested(cx);
        }
    }
    pub(super) fn poll_player(&mut self, cx: &mut Context<Self>) {
        while let Some(event) = self
            .browser
            .system_media
            .as_ref()
            .and_then(|media| media.events.try_recv().ok())
        {
            match event {
                MediaControlEvent::Play => self.play_requested(cx),
                MediaControlEvent::Pause => {
                    self.browser.player.pause();
                    cx.notify();
                }
                MediaControlEvent::Stop => self.browser.player.stop(),
                MediaControlEvent::Toggle => self.toggle_player(cx),
                MediaControlEvent::Next => self.next_track(cx),
                MediaControlEvent::Previous => {
                    self.browser.index = self.browser.index.saturating_sub(1);
                    self.play_queue(cx);
                }
                MediaControlEvent::SetPosition(position) => self.browser.player.seek(position.0),
                _ => {}
            }
        }
        if !self.browser.status.has_changed().unwrap_or(false) {
            return;
        }
        let status = self.browser.status.borrow_and_update().clone();
        if let Some(media) = &mut self.browser.system_media {
            media.publish(
                &status,
                self.browser
                    .queue
                    .iter()
                    .find(|track| Some(track.id) == status.track_id),
            );
        }
        let ended = self.browser.was_playing
            && status.state == AudioState::Stopped
            && status.track_id.is_some();
        if status.state == AudioState::Playing {
            self.browser.was_playing = true;
        }
        if ended {
            self.browser.was_playing = false;
            self.next_track(cx);
        }
        cx.notify();
    }

    fn upload(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        if self.browser.uploading {
            return;
        }
        let previous = self.browser.upload.clone();
        let device = connection.device_id();
        self.browser.uploading = true;
        self.browser.message = "Отправляем файл…".into();
        cx.notify();
        let task = self.runtime.spawn(async move {
            let draft = if let Some(path) = path {
                UploadDraft::open(path).await
            } else {
                previous.ok_or(ClientError::InvalidInput)
            };
            match draft {
                Ok(draft) => {
                    let result = draft.send(&connection).await;
                    (Some(draft), result)
                }
                Err(error) => (None, Err(error)),
            }
        });
        cx.spawn(async move |this, cx| {
            let (draft, result) = task
                .await
                .unwrap_or((None, Err(ClientError::ServerUnavailable)));
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.device_id() != device)
                {
                    return;
                }
                this.browser.uploading = false;
                this.browser.upload = None;
                match result {
                    Ok(job) if matches!(job.status, JobStatus::Succeeded) => {
                        this.browser.message = "Трек добавлен в библиотеку.".into();
                        this.load_library(false, cx);
                    }
                    Ok(_) => this.browser.message = "Сервер не смог импортировать файл.".into(),
                    Err(error) => {
                        this.browser.message = error.to_string();
                        if matches!(
                            error,
                            ClientError::ServerUnavailable | ClientError::RateLimited
                        ) {
                            this.browser.upload = draft;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_file(&mut self, cx: &mut Context<Self>) {
        let request = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Выбери аудиофайл".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = request.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| this.upload(Some(path), cx));
            }
        })
        .detach();
    }

    pub(super) fn render_library(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.browser.status.borrow().clone();
        let mut list = div()
            .id("catalog-results")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        for (index, track) in self.browser.tracks.iter().enumerate() {
            let label = format!(
                "{}   ·   {}",
                track.title.as_ref().unwrap_or(&track.filename),
                track.artist.as_deref().unwrap_or("Неизвестный исполнитель")
            );
            list = list.child(
                div().py_1().child(
                    Button::new(("track", index))
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| this.start_track(index, cx))),
                ),
            );
        }
        for (index, group) in self.browser.groups.iter().enumerate() {
            let section = if self.browser.section == Section::Albums {
                Section::Album(group.id)
            } else {
                Section::Artist(group.id)
            };
            list = list.child(
                div().py_1().child(
                    Button::new(("group", index))
                        .label(group.name.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.browser.section = section;
                            this.load_library(false, cx);
                        })),
                ),
            );
        }
        if self.browser.cursor.is_some() {
            list = list.child(
                Button::new("more")
                    .label("Ещё")
                    .disabled(self.browser.loading)
                    .on_click(cx.listener(|this, _, _, cx| this.load_library(true, cx))),
            );
        } else if self.browser.tracks.is_empty()
            && self.browser.groups.is_empty()
            && !self.browser.loading
        {
            list = list.child(div().text_color(rgb(0x91a0b4)).child("Ничего не найдено"));
        }
        let mut actions = div().flex().gap_2().child(
            Button::new("upload")
                .label("Загрузить файл")
                .disabled(self.browser.uploading)
                .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
        );
        if let Some(upload) = &self.browser.upload {
            actions = actions.child(
                Button::new("resume-upload")
                    .label(format!("Продолжить · {}", upload.filename()))
                    .disabled(self.browser.uploading)
                    .on_click(cx.listener(|this, _, _, cx| this.upload(None, cx))),
            );
        }
        let mut categories = div().flex().gap_2();
        for (index, (label, section)) in [
            ("Треки", Section::Tracks),
            ("Альбомы", Section::Albums),
            ("Исполнители", Section::Artists),
        ]
        .into_iter()
        .enumerate()
        {
            categories = categories.child(Button::new(("section", index)).label(label).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.browser.section = section;
                    this.load_library(false, cx);
                }),
            ));
        }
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
                            this.browser.section = Section::Tracks;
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
            .child(actions)
            .child(quality)
            .child(if self.browser.loading {
                "Загрузка библиотеки…".into()
            } else {
                self.browser.message.clone()
            })
            .child(list)
            .child(self.transport(&status, cx))
    }

    fn transport(&self, status: &AudioStatus, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self
            .browser
            .queue
            .iter()
            .find(|track| Some(track.id) == status.track_id)
            .map(|track| track.title.as_ref().unwrap_or(&track.filename).as_str())
            .unwrap_or("Выбери трек");
        let state = match status.state {
            AudioState::Loading => "Подготовка аудио",
            AudioState::Waiting => "Ожидаем сеть",
            AudioState::Playing => "Воспроизведение",
            AudioState::Paused => "Пауза",
            AudioState::Stopped => "Остановлено",
            AudioState::Failed => "Ошибка воспроизведения",
        };
        let seconds = status.position.as_secs();
        let playing = self.is_play_requested();
        let repeat = if self.browser.repeat {
            "Повтор включён"
        } else {
            "Повтор"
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
                            .on_click(cx.listener(|this, _, _, _| this.browser.player.stop())),
                    )
                    .child(Button::new("rewind").label("−10 с").on_click(cx.listener(
                        |this, _, _, _| {
                            let position = this.browser.status.borrow().position;
                            this.browser
                                .player
                                .seek(position.saturating_sub(Duration::from_secs(10)));
                        },
                    )))
                    .child(Button::new("forward").label("+10 с").on_click(cx.listener(
                        |this, _, _, _| {
                            let position = this.browser.status.borrow().position;
                            this.browser.player.seek(position + Duration::from_secs(10));
                        },
                    )))
                    .child(
                        Button::new("prev")
                            .label("Предыдущий")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.browser.index = this.browser.index.saturating_sub(1);
                                this.play_queue(cx);
                            })),
                    )
                    .child(
                        Button::new("next")
                            .label("Следующий")
                            .on_click(cx.listener(|this, _, _, cx| this.next_track(cx))),
                    )
                    .child(Button::new("repeat").label(repeat).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.browser.repeat = !this.browser.repeat;
                            cx.notify();
                        },
                    )))
                    .child(Button::new("shuffle").label(shuffle).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.browser.seed = if this.browser.seed.is_none() {
                                Some(Uuid::new_v4())
                            } else {
                                None
                            };
                            this.browser.reorder();
                            cx.notify();
                        },
                    ))),
            )
    }
}
