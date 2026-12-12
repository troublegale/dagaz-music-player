use super::*;
use dagaz_protocol::ManifestCreate;
use dagaz_windows::downloads::{
    DownloadMode, OfflineStore, OfflineTrack, PendingDownload, Selection,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct OfflineView {
    pub(super) store: Option<OfflineStore>,
    pub(super) rows: std::collections::BTreeMap<Uuid, OfflineTrack>,
    partial: std::collections::HashSet<Uuid>,
    selections: Vec<Selection>,
    pub(super) group: Option<Uuid>,
    request: u64,
    task: Option<CancellationToken>,
    message: String,
    retry: Option<PendingDownload>,
    quality: Option<Quality>,
}

impl Drop for OfflineView {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.cancel();
        }
    }
}

fn quality_label(quality: Quality) -> &'static str {
    match quality {
        Quality::Original => "Оригинал",
        Quality::High => "Высокое",
        Quality::Low => "Низкое",
    }
}

impl OfflineView {
    pub(super) fn badge(&self, id: Uuid, revision: Option<i64>) -> Option<Div> {
        let Some(saved) = self.rows.get(&id) else {
            return self
                .partial
                .contains(&id)
                .then(|| div().child("Скачивание не завершено"));
        };
        let state = if saved.deleted {
            " · Удалён на сервере"
        } else if revision.unwrap_or(saved.track.revision) > saved.media.revision {
            " · Есть обновление"
        } else {
            ""
        };
        Some(div().child(format!("↓ {}{state}", quality_label(saved.media.quality))))
    }
}

impl Dagaz {
    pub(in crate::app) fn open_offline(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        let device = connection.device_id();
        let profile = self.profile.clone();
        let task = self.runtime.spawn(async move {
            OfflineStore::open(&profile, connection.base_url().as_str()).await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::Storage));
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|value| value.device_id() != device)
                {
                    return;
                }
                match result {
                    Ok(store) => {
                        this.browser.offline.store = Some(store);
                        this.load_saved(None, cx);
                        this.update_local_catalog(cx);
                    }
                    Err(error) => this.browser.offline.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn update_local_catalog(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(connection)) =
            (self.browser.offline.store.clone(), self.connection.clone())
        else {
            return;
        };
        let device = connection.device_id();
        let task = self
            .runtime
            .spawn(async move { store.sync(&connection).await });
        cx.spawn(async move |this, cx| {
            if matches!(task.await, Ok(Ok(()))) {
                let _ = this.update(cx, |this, cx| {
                    if this
                        .connection
                        .as_ref()
                        .is_some_and(|connection| connection.device_id() == device)
                    {
                        let group = this.browser.offline.group;
                        this.load_saved(group, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn load_saved(&mut self, group: Option<Uuid>, cx: &mut Context<Self>) {
        let (Some(store), Some(connection)) =
            (self.browser.offline.store.clone(), self.connection.clone())
        else {
            return;
        };
        let device = connection.device_id();
        self.browser.offline.request += 1;
        let request = self.browser.offline.request;
        self.browser.offline.group = group;
        let query = if self.browser.section == Section::Offline {
            self.browser.search.read(cx).value().trim().to_owned()
        } else {
            String::new()
        };
        let task = self.runtime.spawn(async move {
            let all = store.search("").await?;
            let mut rows = if query.is_empty() {
                all.clone()
            } else {
                store.search(&query).await?
            };
            let selections = store.selections().await?;
            let visible = if let Some(id) = group {
                let selected = store.selection_tracks(id).await?;
                let membership = rows
                    .iter()
                    .map(|row| row.track.id)
                    .collect::<std::collections::HashSet<_>>();
                selected
                    .into_iter()
                    .filter(|track| membership.contains(&track.id))
                    .collect()
            } else {
                rows.drain(..).map(|row| row.track).collect::<Vec<_>>()
            };
            Ok::<_, ClientError>((
                all,
                selections,
                visible,
                store.pending().await?,
                store.partial_tracks().await,
            ))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::Storage));
            let _ = this.update(cx, |this, cx| {
                if this.browser.offline.request != request
                    || this
                        .connection
                        .as_ref()
                        .is_none_or(|value| value.device_id() != device)
                {
                    return;
                }
                match result {
                    Ok((rows, selections, visible, pending, partial)) => {
                        if this.browser.offline.task.is_none() {
                            this.browser.offline.retry = pending;
                        }
                        this.browser.offline.rows =
                            rows.into_iter().map(|row| (row.track.id, row)).collect();
                        this.browser.offline.selections = selections;
                        this.browser.offline.partial = partial;
                        if this.browser.section == Section::Offline {
                            this.browser.displayed_section = Section::Offline;
                            this.browser.tracks = visible;
                            this.browser.groups.clear();
                            this.browser.playlists.clear();
                            this.browser.cursor = None;
                        }
                    }
                    Err(error) => this.browser.offline.message = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn select_offline(&mut self, cx: &mut Context<Self>) {
        self.browser.request += 1;
        self.browser.loading = false;
        self.browser.section = Section::Offline;
        self.browser.displayed_section = Section::Offline;
        self.browser.tracks.clear();
        self.browser.groups.clear();
        self.browser.playlists.clear();
        self.browser.cursor = None;
        self.load_saved(None, cx);
        cx.notify();
    }

    fn save_offline(
        &mut self,
        id: Uuid,
        label: String,
        request: ManifestCreate,
        mode: DownloadMode,
        cx: &mut Context<Self>,
    ) {
        let (Some(store), Some(connection)) =
            (self.browser.offline.store.clone(), self.connection.clone())
        else {
            return;
        };
        if self.browser.offline.task.is_some() {
            return;
        }
        let device = connection.device_id();
        let cancel = CancellationToken::new();
        self.browser.offline.task = Some(cancel.clone());
        self.browser.offline.retry = Some((id, label.clone(), request.clone(), mode));
        self.browser.offline.message = format!("Скачиваем «{label}»…");
        let task = self.runtime.spawn(async move {
            store
                .download(&connection, id, &label, request, mode, cancel)
                .await
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::Storage));
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.device_id() != device)
                {
                    return;
                }
                let paused = this
                    .browser
                    .offline
                    .task
                    .take()
                    .is_some_and(|task| task.is_cancelled());
                this.browser.offline.message = match result {
                    Ok(()) => {
                        this.browser.covers.retain(|_, image| image.is_some());
                        this.browser.offline.retry = None;
                        "Сохранено для офлайна.".into()
                    }
                    Err(_) if paused => "Скачивание приостановлено.".into(),
                    Err(error) => error.to_string(),
                };
                let group = this.browser.offline.group;
                this.load_saved(group, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn offline_button(
        &self,
        kind: SelectionKind,
        id: Uuid,
        label: String,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Button {
        let selection = dagaz_windows::editor::edit_operation(Uuid::nil(), (&kind, id));
        Button::new(("offline-save", index))
            .label("Скачать")
            .disabled(self.browser.offline.store.is_none() || self.browser.offline.task.is_some())
            .on_click(cx.listener(move |this, _, _, cx| {
                let quality = this.browser.offline.quality.unwrap_or(Quality::High);
                this.save_offline(
                    selection,
                    label.clone(),
                    ManifestCreate {
                        kind: kind.clone(),
                        id,
                        quality,
                    },
                    DownloadMode::Save,
                    cx,
                );
            }))
    }

    pub(super) fn remove_detached_button(
        &self,
        id: Uuid,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        self.browser.offline.rows.get(&id)?.detached.then(|| {
            Button::new(("remove-offline-track", index))
                .label("Убрать с устройства")
                .disabled(self.browser.offline.task.is_some())
                .on_click(cx.listener(move |this, _, _, cx| this.remove_saved(id, true, cx)))
        })
    }

    fn remove_saved(&mut self, id: Uuid, detached_track: bool, cx: &mut Context<Self>) {
        let Some(store) = self.browser.offline.store.clone() else {
            return;
        };
        let device = self
            .connection
            .as_ref()
            .map(|connection| connection.device_id());
        let task = self.runtime.spawn(async move {
            if detached_track {
                store.remove_detached_track(id).await
            } else {
                store.remove_selection(id).await
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Err(ClientError::Storage));
            let _ = this.update(cx, |this, cx| {
                if this
                    .connection
                    .as_ref()
                    .map(|connection| connection.device_id())
                    != device
                {
                    return;
                }
                this.browser.offline.message = result.err().map_or_else(
                    || "Скачанное удалено с устройства.".into(),
                    |error| error.to_string(),
                );
                this.load_saved(None, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn offline_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let service = &self.browser.offline;
        let mut panel = div().flex().flex_col().gap_1();
        if !service.message.is_empty() {
            panel = panel.child(service.message.clone());
        }
        if service.task.is_some() {
            panel = panel.child(
                Button::new("pause-offline-download")
                    .label("Приостановить скачивание")
                    .on_click(cx.listener(|this, _, _, _| {
                        if let Some(task) = &this.browser.offline.task {
                            task.cancel();
                        }
                    })),
            );
        } else if let Some((_, label, _, _)) = &service.retry {
            panel = panel.child(
                Button::new("resume-offline-download")
                    .label(format!("Продолжить скачивание «{label}»"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some((id, label, request, mode)) = this.browser.offline.retry.clone()
                        {
                            this.save_offline(id, label, request, mode, cx);
                        }
                    })),
            );
        }
        let mut controls = div()
            .flex()
            .flex_wrap()
            .gap_1()
            .items_center()
            .child("Качество скачивания");
        for (index, quality) in [Quality::Original, Quality::High, Quality::Low]
            .into_iter()
            .enumerate()
        {
            let mut button = Button::new(("download-quality", index)).label(quality_label(quality));
            if service.quality.unwrap_or(Quality::High) == quality {
                button = button.primary();
            }
            controls = controls.child(button.on_click(cx.listener(move |this, _, _, cx| {
                this.browser.offline.quality = Some(quality);
                cx.notify();
            })));
        }
        panel = panel.child(controls);
        if self.browser.section != Section::Offline {
            return panel;
        }
        panel = panel.child(
            Button::new("offline-all")
                .label("Все скачанные")
                .on_click(cx.listener(|this, _, _, cx| this.load_saved(None, cx))),
        );
        let mut groups = div()
            .id("offline-groups")
            .max_h(px(120.))
            .overflow_y_scroll();
        for (index, selection) in service.selections.iter().enumerate() {
            let id = selection.id;
            let mut row = div().flex().gap_2().items_center().child(
                Button::new(("offline-group", index))
                    .label(selection.label.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.load_saved(Some(id), cx))),
            );
            if let Some(request) = selection.request.clone() {
                let label = selection.label.clone();
                row = row.child(
                    Button::new(("refresh-offline", index))
                        .label("Обновить скачанное")
                        .disabled(service.task.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.save_offline(
                                id,
                                label.clone(),
                                request.clone(),
                                DownloadMode::Refresh,
                                cx,
                            );
                        })),
                );
                let label = selection.label.clone();
                row = row.child(
                    Button::new(("replace-offline-quality", index))
                        .label("Заменить качество копии")
                        .disabled(service.task.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut request =
                                selection_request(&this.browser.offline.selections, id);
                            if let Some(request) = request.as_mut() {
                                request.quality =
                                    this.browser.offline.quality.unwrap_or(Quality::High);
                            }
                            if let Some(request) = request {
                                this.save_offline(
                                    id,
                                    label.clone(),
                                    request,
                                    DownloadMode::ReplaceQuality,
                                    cx,
                                );
                            }
                        })),
                );
            }
            groups = groups.child(
                row.child(
                    Button::new(("remove-offline", index))
                        .label("Убрать с устройства")
                        .disabled(service.task.is_some())
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.remove_saved(id, false, cx)),
                        ),
                ),
            );
        }
        panel.child(groups)
    }
}

fn selection_request(list: &[Selection], id: Uuid) -> Option<ManifestCreate> {
    list.iter()
        .find(|selection| selection.id == id)?
        .request
        .clone()
}
