use super::*;
use dagaz_protocol::{JobStatus, MetadataPatch, Patch, TrackRevision};
use dagaz_windows::{
    UploadDraft,
    editor::{collect_upload_files, edit_operation, edited_text},
};
use std::collections::{BTreeMap, HashSet};

struct FailedUpload {
    path: PathBuf,
    draft: Option<UploadDraft>,
    message: String,
}

#[derive(Default)]
enum Form {
    #[default]
    None,
    Tags,
    Playlist,
}

pub(super) struct Management {
    tags: [Entity<InputState>; 4],
    name: Entity<InputState>,
    original: [String; 4],
    clear: [bool; 4],
    form: Form,
    selected: BTreeMap<Uuid, Track>,
    cover: Option<PathBuf>,
    cover_id: Patch<Uuid>,
    operation: Uuid,
    busy: bool,
    offline: bool,
    playlist: Option<Playlist>,
    entries: Vec<(Uuid, String)>,
    delete_confirm: bool,
    delete_track: bool,
    upload: Option<tokio::task::AbortHandle>,
    upload_events: Option<mpsc::Receiver<String>>,
    upload_message: String,
    failed: Vec<FailedUpload>,
}

impl Management {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Dagaz>) -> Self {
        Self {
            tags: std::array::from_fn(|_| cx.new(|cx| InputState::new(window, cx))),
            name: cx.new(|cx| InputState::new(window, cx)),
            original: Default::default(),
            clear: [false; 4],
            form: Form::None,
            selected: BTreeMap::new(),
            cover: None,
            cover_id: Patch::Missing,
            operation: Uuid::new_v4(),
            busy: false,
            offline: false,
            playlist: None,
            entries: Vec::new(),
            delete_confirm: false,
            delete_track: false,
            upload: None,
            upload_events: None,
            upload_message: String::new(),
            failed: Vec::new(),
        }
    }

    pub(super) fn reset(&mut self) {
        if let Some(upload) = self.upload.take() {
            upload.abort();
        }
        self.upload_events = None;
        self.upload_message.clear();
        self.failed.clear();
        self.selected.clear();
        self.entries.clear();
        self.playlist = None;
        self.form = Form::None;
        self.delete_track = false;
        self.busy = false;
        self.offline = false;
        self.operation = Uuid::new_v4();
    }

    pub(super) fn ready(&self) -> bool {
        !self.offline && !self.busy
    }
    pub(super) fn is_playlist(&self) -> bool {
        matches!(self.form, Form::Playlist)
    }
}

impl Dagaz {
    pub(super) fn open_playlist(
        &mut self,
        id: Option<Uuid>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let form = &mut self.browser.management;
        if !form.ready() {
            return;
        }
        form.form = Form::Playlist;
        form.playlist = None;
        form.entries.clear();
        form.delete_confirm = false;
        form.operation = Uuid::new_v4();
        form.name.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        if let Some(id) = id {
            let operation = form.operation;
            form.busy = true;
            let task = self.runtime.spawn(async move {
                let (playlist, tracks) = connection.playlist_tracks(id).await?;
                let entries = tracks
                    .iter()
                    .map(|track| (track.id, label(track)))
                    .collect();
                Ok::<_, ClientError>((playlist, entries))
            });
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await.unwrap_or(Err(ClientError::ServerUnavailable));
                let _ = this.update_in(cx, |this, window, cx| {
                    let form = &mut this.browser.management;
                    if form.operation != operation {
                        return;
                    }
                    form.busy = false;
                    match result {
                        Ok((playlist, entries)) => {
                            form.name.update(cx, |input, cx| {
                                input.set_value(playlist.name.clone(), window, cx)
                            });
                            form.playlist = Some(playlist);
                            form.entries = entries;
                        }
                        Err(error) => {
                            form.form = Form::None;
                            this.browser.message = error.to_string();
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn save_playlist(&mut self, delete: bool, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let form = &mut self.browser.management;
        let name = form.name.read(cx).value().trim().to_owned();
        if !form.ready() {
            return;
        }
        if !delete && name.is_empty() {
            self.browser.message = "Введи название плейлиста.".into();
            cx.notify();
            return;
        }
        let mut current = form.playlist.clone();
        let entries = form.entries.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let operation = form.operation;
        form.busy = true;
        cx.notify();
        let task = self.runtime.spawn(async move {
            let result = async {
                if delete {
                    let playlist = current.as_ref().ok_or(ClientError::InvalidInput)?;
                    return connection
                        .delete_playlist(
                            playlist,
                            edit_operation(operation, ("delete", playlist.revision)),
                        )
                        .await;
                }
                if current.is_none() {
                    current = Some(
                        connection
                            .create_playlist(
                                name.clone(),
                                edit_operation(operation, ("create", &name)),
                            )
                            .await?,
                    );
                }
                let playlist = current.as_mut().expect("playlist exists");
                if playlist.name != name {
                    let updated = connection
                        .rename_playlist(
                            playlist,
                            name.clone(),
                            edit_operation(operation, ("rename", playlist.revision, &name)),
                        )
                        .await?;
                    playlist.name = updated.name;
                    playlist.revision = updated.revision;
                }
                if playlist.track_ids != entries {
                    let updated = connection
                        .replace_playlist(
                            playlist,
                            entries.clone(),
                            edit_operation(operation, ("tracks", playlist.revision, &entries)),
                        )
                        .await?;
                    playlist.track_ids = entries;
                    playlist.revision = updated.revision;
                }
                Ok::<_, ClientError>(())
            }
            .await;
            (current, result)
        });
        cx.spawn(async move |this, cx| {
            let Ok((playlist, result)) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let form = &mut this.browser.management;
                if form.operation != operation {
                    return;
                }
                form.busy = false;
                form.playlist = playlist;
                form.delete_confirm = false;
                match result {
                    Ok(()) => {
                        form.form = Form::None;
                        this.browser.message = if delete {
                            "Плейлист удалён.".into()
                        } else {
                            "Плейлист сохранён.".into()
                        };
                        this.browser.section = Section::Playlists;
                        this.load_library(false, cx);
                    }
                    Err(error) => this.browser.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_track_from_server(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let form = &mut self.browser.management;
        let Some(track) = form.selected.values().next().cloned() else {
            return;
        };
        if !form.ready() || !form.delete_track || form.selected.len() != 1 {
            return;
        }
        let device = connection.device_id();
        let id = track.id;
        let key = edit_operation(device, ("delete-track", id, track.revision));
        form.busy = true;
        cx.notify();
        let task = self
            .runtime
            .spawn(async move { connection.delete_track(&track, key).await });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::ServerUnavailable));
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.device_id() != device)
                {
                    return;
                }
                let form = &mut this.browser.management;
                form.busy = false;
                form.delete_track = false;
                match result {
                    Ok(()) => {
                        form.selected.remove(&id);
                        form.form = Form::None;
                        this.browser.message = "Трек удалён с сервера.".into();
                        this.load_library(false, cx);
                    }
                    Err(error) => this.browser.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn playlist_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let form = &self.browser.management;
        let mut rows = div()
            .id("playlist-editor-entries")
            .max_h(px(150.))
            .overflow_y_scroll();
        for (index, (id, title)) in form.entries.iter().enumerate() {
            rows = rows.child(
                div()
                    .flex()
                    .gap_1()
                    .items_center()
                    .child(div().flex_1().child(title.clone()))
                    .children(self.browser.offline.badge(*id, None))
                    .child(
                        Button::new(("playlist-up", index))
                            .label("Выше")
                            .disabled(!form.ready() || index == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.browser.management.entries.swap(index, index - 1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("playlist-down", index))
                            .label("Ниже")
                            .disabled(!form.ready() || index + 1 == form.entries.len())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.browser.management.entries.swap(index, index + 1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("playlist-remove", index))
                            .label("Убрать из плейлиста")
                            .disabled(!form.ready())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.browser.management.entries.remove(index);
                                cx.notify();
                            })),
                    ),
            );
        }
        let mut buttons = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("save-playlist")
                    .label("Сохранить плейлист")
                    .primary()
                    .disabled(!form.ready())
                    .on_click(cx.listener(|this, _, _, cx| this.save_playlist(false, cx))),
            )
            .child(
                Button::new("playlist-find-tracks")
                    .label("Найти треки")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.browser.section = Section::Tracks;
                        this.browser
                            .search
                            .update(cx, |input, cx| input.focus(window, cx));
                        this.load_library(false, cx);
                    })),
            );
        if let Some(playlist) = &form.playlist {
            let id = playlist.id;
            buttons = buttons
                .child(
                    Button::new("reload-playlist")
                        .label("Обновить плейлист")
                        .disabled(!form.ready())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_playlist(Some(id), window, cx)
                        })),
                )
                .child(
                    Button::new("delete-playlist")
                        .label("Удалить плейлист")
                        .disabled(!form.ready())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.browser.management.delete_confirm = true;
                            cx.notify();
                        })),
                );
        }
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .child("Название плейлиста")
            .child(Input::new(&form.name).disabled(!form.ready()))
            .child(rows)
            .child(buttons);
        if form.delete_confirm {
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child("Удалить плейлист с сервера? Его треки останутся в библиотеке.")
                    .child(
                        Button::new("confirm-playlist-delete")
                            .label("Удалить")
                            .disabled(!form.ready())
                            .on_click(cx.listener(|this, _, _, cx| this.save_playlist(true, cx))),
                    )
                    .child(
                        Button::new("cancel-playlist-delete")
                            .label("Отмена")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.browser.management.delete_confirm = false;
                                cx.notify();
                            })),
                    ),
            );
        }
        panel
    }

    pub(super) fn library_reachable(&mut self, reachable: bool) {
        self.browser.management.offline = !reachable;
    }

    pub(super) fn poll_upload(&mut self, cx: &mut Context<Self>) {
        let form = &mut self.browser.management;
        if let Some(message) = form
            .upload_events
            .as_ref()
            .and_then(|events| events.try_iter().last())
        {
            form.upload_message = message;
            cx.notify();
        }
    }

    pub(super) fn upload_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.send_uploads(paths, Vec::new(), cx);
    }

    fn send_uploads(
        &mut self,
        paths: Vec<PathBuf>,
        retry: Vec<FailedUpload>,
        cx: &mut Context<Self>,
    ) {
        let management = &mut self.browser.management;
        if management.offline || management.upload.is_some() {
            return;
        }
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let device = connection.device_id();
        let (send, receive) = mpsc::channel();
        management.upload_events = Some(receive);
        management.upload_message = "Проверяем файлы…".into();
        let task = self.runtime.spawn(async move {
            let candidates = tokio::task::spawn_blocking(move || collect_upload_files(&paths))
                .await
                .unwrap_or_default();
            let mut failed = Vec::new();
            let mut files = retry;
            for candidate in candidates {
                match candidate {
                    Ok(path) => files.push(FailedUpload {
                        path,
                        draft: None,
                        message: String::new(),
                    }),
                    Err((path, error)) => failed.push(FailedUpload {
                        path,
                        draft: None,
                        message: error.to_string(),
                    }),
                }
            }
            let total = files.len();
            let mut successes = 0;
            for (index, mut item) in files.into_iter().enumerate() {
                let filename = item
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let _ = send.send(format!("{}/{total} · {filename}", index + 1));
                let result = async {
                    if item.draft.is_none() {
                        item.draft = Some(UploadDraft::open(item.path.clone()).await?);
                    }
                    let draft = item.draft.as_ref().expect("upload opened");
                    draft
                        .send_with_progress(&connection, |offset, size| {
                            let _ = send.send(format!(
                                "{}/{total} · {filename} · {}%",
                                index + 1,
                                (offset as i128 * 100) / size.max(1) as i128
                            ));
                        })
                        .await
                }
                .await;
                item.message = match result {
                    Ok(job) if matches!(job.status, JobStatus::Succeeded) => {
                        successes += 1;
                        continue;
                    }
                    Ok(_) => "Сервер отклонил файл.".into(),
                    Err(error) => {
                        if matches!(error, ClientError::MediaGone) {
                            item.draft = None;
                        }
                        error.to_string()
                    }
                };
                failed.push(item);
            }
            (successes, failed)
        });
        management.upload = Some(task.abort_handle());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let Ok((successes, failed)) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.device_id() != device)
                {
                    return;
                }
                let form = &mut this.browser.management;
                form.upload = None;
                form.upload_events = None;
                form.upload_message = if successes == 0 && failed.is_empty() {
                    "Нет файлов WAV, MP3 или FLAC.".into()
                } else {
                    format!("Добавлено: {successes}. Ошибок: {}.", failed.len())
                };
                form.failed.extend(failed);
                if successes > 0 {
                    this.load_library(false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_upload(&mut self, folders: bool, cx: &mut Context<Self>) {
        let request = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some(
                if folders {
                    "Выбери папки"
                } else {
                    "Выбери аудиофайлы"
                }
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = request.await {
                let _ = this.update(cx, |this, cx| this.upload_paths(paths, cx));
            }
        })
        .detach();
    }

    pub(super) fn track_actions(&self, track: &Track, cx: &mut Context<Self>) -> impl IntoElement {
        let form = &self.browser.management;
        let track = track.clone();
        if form.is_playlist() {
            Button::new(SharedString::from(format!("append-playlist-{}", track.id)))
                .label("Добавить в плейлист")
                .disabled(!form.ready())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.browser
                        .management
                        .entries
                        .push((track.id, label(&track)));
                    cx.notify();
                }))
                .into_any_element()
        } else {
            let selected = form.selected.contains_key(&track.id);
            Button::new(SharedString::from(format!("select-track-{}", track.id)))
                .label(if selected {
                    "Снять выделение"
                } else {
                    "Выбрать"
                })
                .disabled(form.busy || form.delete_track || matches!(form.form, Form::Tags))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let selected = &mut this.browser.management.selected;
                    if selected.remove(&track.id).is_none() {
                        selected.insert(track.id, track.clone());
                    }
                    cx.notify();
                }))
                .into_any_element()
        }
    }

    fn open_tags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = &mut self.browser.management;
        let single = form
            .selected
            .values()
            .next()
            .filter(|_| form.selected.len() == 1);
        form.original = single.map_or_else(Default::default, |track| {
            [
                track.title.clone().unwrap_or_default(),
                track.artist.clone().unwrap_or_default(),
                track.album.clone().unwrap_or_default(),
                track.album_artist.clone().unwrap_or_default(),
            ]
        });
        for (input, value) in form.tags.iter().zip(form.original.iter()) {
            input.update(cx, |input, cx| input.set_value(value.clone(), window, cx));
        }
        form.form = Form::Tags;
        form.clear = [false; 4];
        form.cover_id = Patch::Missing;
        form.cover = None;
        form.operation = Uuid::new_v4();
        form.tags[0].update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn choose_cover(&mut self, cx: &mut Context<Self>) {
        let request = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Обложка JPEG или PNG".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = request.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| {
                    let form = &mut this.browser.management;
                    form.cover = Some(path);
                    form.cover_id = Patch::Missing;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn save_tags(&mut self, cx: &mut Context<Self>) {
        let form = &mut self.browser.management;
        let Some(connection) = self.connection.clone() else {
            return;
        };
        if !form.ready() || form.selected.is_empty() {
            return;
        }
        let [title, artist, album, album_artist] = std::array::from_fn(|index| {
            if form.clear[index] {
                Patch::Clear
            } else {
                edited_text(&form.tags[index].read(cx).value(), &form.original[index])
            }
        });
        let mut patch = MetadataPatch {
            title,
            artist,
            album,
            album_artist,
            artwork_id: form.cover_id.clone(),
            ..Default::default()
        };
        let path = form.cover.clone();
        let selected = form
            .selected
            .values()
            .map(|track| TrackRevision {
                track_id: track.id,
                expected_revision: track.revision,
            })
            .collect::<Vec<_>>();
        let operation = form.operation;
        form.busy = true;
        cx.notify();
        let task = self.runtime.spawn(async move {
            let mut successes = HashSet::new();
            let mut errors = Vec::new();
            let outcome = async {
                if let Some(path) = path {
                    patch.artwork_id = Patch::Set(connection.upload_artwork(&path).await?);
                }
                for chunk in selected.chunks(100) {
                    let key = edit_operation(operation, (&chunk, &patch));
                    let job = connection
                        .edit_metadata(chunk.to_vec(), patch.clone(), key)
                        .await?;
                    if matches!(job.status, JobStatus::Succeeded) {
                        successes.extend(chunk.iter().map(|item| item.track_id));
                    } else {
                        let items = job
                            .result
                            .as_ref()
                            .and_then(|value| value.get("items"))
                            .and_then(serde_json::Value::as_array);
                        for item in items.into_iter().flatten() {
                            if let Some(id) = item
                                .get("track_id")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|id| Uuid::parse_str(id).ok())
                                && item.get("status").and_then(serde_json::Value::as_str)
                                    == Some("succeeded")
                            {
                                successes.insert(id);
                            }
                        }
                        errors.extend(job.errors);
                    }
                }
                Ok::<_, ClientError>(())
            }
            .await;
            (successes, errors, patch.artwork_id, outcome)
        });
        cx.spawn(async move |this, cx| {
            let Ok((successes, errors, artwork, outcome)) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let form = &mut this.browser.management;
                if form.operation != operation {
                    return;
                }
                form.busy = false;
                if matches!(artwork, Patch::Set(_)) {
                    form.cover = None;
                    form.cover_id = artwork;
                }
                if outcome.is_ok() {
                    form.selected.retain(|id, _| !successes.contains(id));
                    if form.selected.is_empty() {
                        form.form = Form::None;
                    }
                }
                let conflicts = errors
                    .iter()
                    .filter(|error| error.code == "revision_conflict")
                    .count();
                this.browser.message = match outcome {
                    Ok(()) => format!(
                        "Сохранено: {}. Конфликтов: {conflicts}. Осталось выделено: {}.",
                        successes.len(),
                        form.selected.len()
                    ),
                    Err(error) => format!("Сохранено: {}. {error}", successes.len()),
                };
                if !successes.is_empty() {
                    this.load_library(false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let form = &mut self.browser.management;
        let ids = form.selected.keys().copied().collect::<Vec<_>>();
        let operation = form.operation;
        form.busy = true;
        cx.notify();
        let task = self.runtime.spawn(async move {
            let mut revisions = Vec::new();
            for id in ids {
                revisions.push(connection.track(id).await?);
            }
            Ok::<_, ClientError>(revisions)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::ServerUnavailable));
            let _ = this.update_in(cx, |this, window, cx| {
                let form = &mut this.browser.management;
                if form.operation != operation {
                    return;
                }
                form.busy = false;
                match result {
                    Ok(tracks) => {
                        let current = tracks
                            .iter()
                            .map(|track| {
                                format!(
                                    "{} · {} · {}",
                                    label(track),
                                    track.artist.as_deref().unwrap_or("—"),
                                    track.album.as_deref().unwrap_or("—")
                                )
                            })
                            .collect::<Vec<_>>();
                        form.selected = tracks.into_iter().map(|track| (track.id, track)).collect();
                        this.open_tags(window, cx);
                        this.browser.message = format!(
                            "Актуальные теги: {}. Введи правки заново.",
                            current.join(" / ")
                        );
                    }
                    Err(error) => this.browser.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn management_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let form = &self.browser.management;
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("upload-files")
                    .label("Загрузить файлы")
                    .disabled(form.offline || form.upload.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.choose_upload(false, cx))),
            )
            .child(
                Button::new("upload-folder")
                    .label("Загрузить папки")
                    .disabled(form.offline || form.upload.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.choose_upload(true, cx))),
            )
            .child(
                Button::new("manage-tags")
                    .label(format!("Править теги · {}", form.selected.len()))
                    .disabled(!form.ready() || form.selected.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.open_tags(window, cx))),
            )
            .child(
                Button::new("new-playlist")
                    .label("Новый плейлист")
                    .disabled(!form.ready())
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_playlist(None, window, cx)),
                    ),
            )
            .children(
                (form.selected.len() == 1 && matches!(form.form, Form::None)).then(|| {
                    Button::new("remove-track")
                        .label("Удалить трек с сервера")
                        .disabled(!form.ready() || form.delete_track)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.browser.management.delete_track = true;
                            cx.notify();
                        }))
                }),
            )
            .child(
                Button::new("reload-catalog")
                    .label("Обновить")
                    .on_click(cx.listener(|this, _, _, cx| this.load_library(false, cx))),
            )
    }

    pub(super) fn management_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let form = &self.browser.management;
        let mut panel = div().flex().flex_col().gap_2();
        if form.offline {
            panel = panel.child("Сервер недоступен. Изменения отключены до обновления библиотеки.");
        }
        if !form.upload_message.is_empty() {
            panel = panel.child(form.upload_message.clone());
        }
        if form.delete_track
            && let Some(track) = form.selected.values().next()
        {
            panel = panel.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(format!(
                        "Удалить «{}» с сервера и из всех плейлистов?",
                        label(track)
                    ))
                    .child(
                        Button::new("remove-track-confirm")
                            .label("Удалить с сервера")
                            .disabled(!form.ready())
                            .on_click(
                                cx.listener(|this, _, _, cx| this.remove_track_from_server(cx)),
                            ),
                    )
                    .child(
                        Button::new("remove-track-cancel")
                            .label("Отмена")
                            .disabled(form.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.browser.management.delete_track = false;
                                cx.notify();
                            })),
                    ),
            );
        }
        if !form.failed.is_empty() {
            let mut failures = div()
                .id("upload-failures")
                .max_h(px(100.))
                .overflow_y_scroll();
            for (index, failure) in form.failed.iter().enumerate() {
                failures = failures.child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(format!("{} · {}", failure.path.display(), failure.message))
                        .child(
                            Button::new(("retry-file", index))
                                .label("Повторить")
                                .disabled(form.offline || form.upload.is_some())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let retry = this.browser.management.failed.remove(index);
                                    this.send_uploads(Vec::new(), vec![retry], cx);
                                })),
                        ),
                );
            }
            panel = panel.child(failures);
        }
        match form.form {
            Form::None => {}
            Form::Tags => {
                let mut fields = div()
                    .id("metadata-fields")
                    .max_h(px(210.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1();
                for (index, title) in ["Название", "Исполнитель", "Альбом", "Исполнитель альбома"]
                    .into_iter()
                    .enumerate()
                {
                    fields = fields.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().w(px(150.)).child(title))
                            .child(
                                div().flex_1().child(
                                    Input::new(&form.tags[index])
                                        .disabled(!form.ready() || form.clear[index]),
                                ),
                            )
                            .child(
                                Button::new(("clear-tag", index))
                                    .label(if form.clear[index] {
                                        "Отменить очистку"
                                    } else {
                                        "Очистить"
                                    })
                                    .disabled(!form.ready())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.browser.management.clear[index] =
                                            !this.browser.management.clear[index];
                                        cx.notify();
                                    })),
                            ),
                    );
                }
                panel = panel.child(fields).child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Button::new("pick-cover")
                                .label(
                                    if form.cover.is_some()
                                        || matches!(form.cover_id, Patch::Set(_))
                                    {
                                        "Обложка выбрана"
                                    } else {
                                        "Выбрать обложку"
                                    },
                                )
                                .disabled(!form.ready())
                                .on_click(cx.listener(|this, _, _, cx| this.choose_cover(cx))),
                        )
                        .child(
                            Button::new("clear-cover")
                                .label(if matches!(form.cover_id, Patch::Clear) {
                                    "Оставить обложку"
                                } else {
                                    "Убрать обложку"
                                })
                                .disabled(!form.ready())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let form = &mut this.browser.management;
                                    form.cover = None;
                                    form.cover_id = if matches!(form.cover_id, Patch::Clear) {
                                        Patch::Missing
                                    } else {
                                        Patch::Clear
                                    };
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("save-tags")
                                .label("Сохранить теги")
                                .primary()
                                .disabled(!form.ready() || form.selected.is_empty())
                                .on_click(cx.listener(|this, _, _, cx| this.save_tags(cx))),
                        )
                        .child(
                            Button::new("refresh-tags")
                                .label("Загрузить актуальные теги")
                                .disabled(!form.ready() || form.selected.is_empty())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.refresh_selected(window, cx)
                                })),
                        ),
                );
            }
            Form::Playlist => panel = panel.child(self.playlist_panel(cx)),
        }
        if !matches!(form.form, Form::None) {
            panel = panel.child(
                Button::new("close-editor")
                    .label("Закрыть редактор")
                    .disabled(form.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.browser.management.form = Form::None;
                        cx.notify();
                    })),
            );
        }
        panel
    }
}

fn label(track: &Track) -> String {
    track
        .title
        .clone()
        .unwrap_or_else(|| track.filename.clone())
}
