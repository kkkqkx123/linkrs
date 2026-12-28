use gpui_kit::assets::IconName;
use gpui_kit::base::dock::PanelEvent;
use gpui_kit::base::{Disableable as _, Selectable as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable as _, WindowExt as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, ClickEvent, Context, ElementId,
    Entity, EventEmitter, Focusable, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use linkrs_wire::batch::{BatchItem, BatchResultData, BatchStatus, BatchStatusResponse, BatchType};

use crate::components::{
    form_row, kv_list, page_body, page_column, panel_header, render_json_block, selectable_text,
    selectable_text_with_id, Cell, Column, SimpleTable,
};
use crate::metrics::PAGE_PAD_X;
use crate::services::batch_service;

/// Error rows rendered in the result table before collapsing the remainder
/// into a count footnote.
const ERROR_ROWS_LIMIT: usize = 50;

/// Batch job panel: create a bulk-load task, append JSON items, execute it
/// and poll its status with a progress bar. Known task ids are kept in the
/// panel for the session; status refreshes automatically while running.
pub struct BatchPanel {
    space_id: Entity<InputState>,
    batch_size: Entity<InputState>,
    batch_type: BatchType,
    items_text: Entity<InputState>,
    batch_id: Option<String>,
    /// Every batch created in this panel session, for multi-select cancel.
    batches: Vec<String>,
    selected_batches: std::collections::BTreeSet<String>,
    status: Option<BatchStatusResponse>,
    /// Execution result from the last execute call, including per-item
    /// errors rendered as a table.
    result: Option<BatchResultData>,
    auto_poll: bool,
    busy: bool,
    message: Option<SharedString>,
    error: Option<SharedString>,
    focus_handle: gpui_kit::FocusHandle,
}

impl BatchPanel {
    pub(crate) const PANEL_NAME: &'static str = "Batch";

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = crate::state::AppState::global(cx);
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        let locale = crate::i18n::locale(cx);
        let space_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("batch.spaceIdPlaceholder", locale))
        });
        let batch_size = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("batch.batchSizePlaceholder", locale))
        });
        batch_size.update(cx, |field, cx| {
            field.set_value("500", window, cx);
        });
        let items_text = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("batch.itemsPlaceholder", locale))
        });
        Self {
            space_id,
            batch_size,
            batch_type: BatchType::Mixed,
            items_text,
            batch_id: None,
            batches: Vec::new(),
            selected_batches: std::collections::BTreeSet::new(),
            status: None,
            result: None,
            auto_poll: true,
            busy: false,
            message: None,
            error: None,
            focus_handle: cx.focus_handle(),
        }
    }

    fn parse_space(&self, cx: &App) -> Option<u64> {
        self.space_id.read(cx).value().trim().parse::<u64>().ok()
    }

    fn parse_batch_size(&self, cx: &App) -> usize {
        self.batch_size
            .read(cx)
            .value()
            .trim()
            .parse::<usize>()
            .unwrap_or(500)
            .max(1)
    }

    fn parse_items(&self, cx: &App) -> Result<Vec<BatchItem>, String> {
        let text = self.items_text.read(cx).value().to_string();
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str::<Vec<BatchItem>>(&text).map_err(|error| {
            crate::i18n::tf("batch.itemsArrayError", crate::i18n::locale(cx), error)
        })
    }

    fn create(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(space_id) = self.parse_space(cx) else {
            self.error =
                Some(crate::i18n::t("batch.spaceIdRequired", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        };
        let batch_size = self.parse_batch_size(cx);
        let batch_type = self.batch_type;

        self.busy = true;
        self.error = None;
        cx.notify();
        let task = batch_service::create(cx, space_id, batch_type, batch_size);
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match outcome {
                    Ok(batch_id) => {
                        this.batch_id = Some(batch_id.clone());
                        if !this.batches.contains(&batch_id) {
                            this.batches.push(batch_id.clone());
                        }
                        this.status = None;
                        this.result = None;
                        this.message = Some(
                            crate::i18n::tf("batch.created", crate::i18n::locale(cx), &batch_id)
                                .into(),
                        );
                        this.poll(cx);
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.error, &error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Load the items JSON array from a file chosen in the system dialog.
    fn load_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::i18n::t("batch.loadPrompt", crate::i18n::locale(cx)).into()),
        });
        cx.spawn_in(window, async move |this, window| {
            let paths = receiver.await;
            _ = this.update_in(window, move |this, window, cx| {
                match paths {
                    Ok(Ok(Some(mut list))) if !list.is_empty() => {
                        let path = list.remove(0);
                        match std::fs::read_to_string(&path) {
                            Ok(text) => {
                                this.items_text.update(cx, |field, cx| {
                                    field.set_value(text, window, cx);
                                });
                                this.error = None;
                                this.message = Some(
                                    crate::i18n::tf(
                                        "batch.loaded",
                                        crate::i18n::locale(cx),
                                        path.display(),
                                    )
                                    .into(),
                                );
                            }
                            Err(error) => {
                                this.error = Some(
                                    crate::i18n::tf_args(
                                        "batch.cannotRead",
                                        crate::i18n::locale(cx),
                                        &[&path.display(), &error],
                                    )
                                    .into(),
                                );
                            }
                        }
                    }
                    _ => {
                        this.message = Some(
                            crate::i18n::t("batch.fileCancelled", crate::i18n::locale(cx)).into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_items(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(batch_id) = self.batch_id.clone() else {
            self.error = Some(crate::i18n::t("batch.createFirst", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        };
        let items = match self.parse_items(cx) {
            Ok(items) => items,
            Err(message) => {
                self.error = Some(message.into());
                cx.notify();
                return;
            }
        };
        if items.is_empty() {
            self.error = Some(crate::i18n::t("batch.pasteItems", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        }
        self.busy = true;
        cx.notify();
        let task = batch_service::add_items(cx, &batch_id, items);
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match outcome {
                    Ok(accepted) => {
                        this.message = Some(
                            crate::i18n::tf("batch.added", crate::i18n::locale(cx), accepted)
                                .into(),
                        );
                        this.poll(cx);
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.error, &error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn execute(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(batch_id) = self.batch_id.clone() else {
            self.error = Some(crate::i18n::t("batch.executeFirst", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        };
        self.busy = true;
        cx.notify();
        let task = batch_service::execute(cx, &batch_id);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            this.update_in(window, |this, window, cx| {
                this.busy = false;
                match outcome {
                    Ok(response) => {
                        this.result = Some(response.result);
                        this.message = Some(
                            crate::i18n::t("batch.executionStarted", crate::i18n::locale(cx))
                                .into(),
                        );
                        window.push_notification(
                            Notification::success(crate::i18n::t(
                                "batch.executionStartedNotify",
                                crate::i18n::locale(cx),
                            )),
                            cx,
                        );
                        this.poll(cx);
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.error, &error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let Some(batch_id) = self.batch_id.clone() else {
            return;
        };
        let task = batch_service::status(cx, &batch_id);
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                match outcome {
                    Ok(status) => {
                        let running = status.status == BatchStatus::Running
                            || status.status == BatchStatus::Created;
                        this.status = Some(status);
                        this.error = None;
                        // Keep polling while the task is live and auto-poll is on.
                        if running && this.auto_poll {
                            let view = cx.entity().downgrade();
                            cx.spawn(async move |_this, cx| {
                                cx.background_executor()
                                    .timer(std::time::Duration::from_secs(2))
                                    .await;
                                _ = view.update(cx, |this, cx| this.poll(cx));
                            })
                            .detach();
                        }
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.error, &error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(batch_id) = self.batch_id.clone() else {
            return;
        };
        let task = batch_service::cancel(cx, &batch_id);
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                match outcome {
                    Ok(()) => {
                        this.message = Some(
                            crate::i18n::t("batch.cancelRequested", crate::i18n::locale(cx)).into(),
                        );
                        this.poll(cx);
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.error, &error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Cancel every checked batch, then refresh the active one.
    fn cancel_selected(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.selected_batches.iter().cloned().collect();
        if ids.is_empty() {
            return;
        }
        let tasks: Vec<_> = ids.iter().map(|id| batch_service::cancel(cx, id)).collect();
        let count = ids.len();
        cx.spawn(async move |this, cx| {
            let mut done = 0usize;
            for task in tasks {
                if task.await.is_ok() {
                    done += 1;
                }
            }
            this.update(cx, |this, cx| {
                this.selected_batches.clear();
                this.message = Some(
                    crate::i18n::tf("batch.cancelledCount", crate::i18n::locale(cx), done).into(),
                );
                this.poll(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        let _ = count;
    }

    fn delete(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(batch_id) = self.batch_id.clone() else {
            return;
        };
        let task = batch_service::delete(cx, &batch_id);
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                match outcome {
                    Ok(()) => {
                        this.message = Some(
                            crate::i18n::tf("batch.deleted", crate::i18n::locale(cx), &batch_id)
                                .into(),
                        );
                        this.batch_id = None;
                        this.status = None;
                        this.result = None;
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.error, &error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn progress_value(&self) -> Option<f32> {
        let status = self.status.as_ref()?;
        let value = serde_json::to_value(status).ok()?;
        value
            .get("progress")
            .and_then(|progress| progress.as_f64())
            .map(|progress| progress.clamp(0.0, 1.0) as f32)
            .or_else(|| {
                let total = value.get("total").and_then(|v| v.as_u64())?;
                let done = value.get("processed").and_then(|v| v.as_u64()).unwrap_or(0);
                if total == 0 {
                    None
                } else {
                    Some((done as f32 / total as f32).clamp(0.0, 1.0))
                }
            })
    }

    fn render_form(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let batch_type = self.batch_type;
        v_flex()
            .gap_2()
            .p_3()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(SharedString::from(crate::i18n::t(
                        "batch.newTask",
                        crate::i18n::locale(cx),
                    ))),
            )
            .child(form_row(
                crate::i18n::t("batch.spaceId", crate::i18n::locale(cx)),
                self.space_id.clone(),
                cx,
            ))
            .child(form_row(
                crate::i18n::t("batch.batchSize", crate::i18n::locale(cx)),
                self.batch_size.clone(),
                cx,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(crate::i18n::t(
                                "batch.type",
                                crate::i18n::locale(cx),
                            ))),
                    )
                    .child(
                        h_flex().gap_1().items_center().children(
                            [BatchType::Vertex, BatchType::Edge, BatchType::Mixed]
                                .into_iter()
                                .map(|candidate| {
                                    Button::new(format!("batch-type-{candidate}"))
                                        .label(candidate.to_string())
                                        .xsmall()
                                        .selected(batch_type == candidate)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.batch_type = candidate;
                                            cx.notify();
                                        }))
                                }),
                        ),
                    ),
            )
            .child(
                Button::new("batch-create")
                    .label(crate::i18n::t("batch.create", crate::i18n::locale(cx)))
                    .icon(IconName::Plus)
                    .primary()
                    .xsmall()
                    .disabled(self.busy)
                    .on_click(cx.listener(Self::create)),
            )
    }

    fn render_status(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let empty = crate::i18n::t("common.emptyValue", crate::i18n::locale(cx));
        let batch_id = self.batch_id.clone().unwrap_or_else(|| empty.to_string());
        let status_label = self
            .status
            .as_ref()
            .map(|status| status.status.to_string())
            .unwrap_or_else(|| {
                crate::i18n::t("common.unknown", crate::i18n::locale(cx)).to_string()
            });

        v_flex()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().text_color(theme.foreground).child(
                        selectable_text_with_id(
                            ElementId::Name("batch-status-title".into()),
                            crate::i18n::tf("batch.title", crate::i18n::locale(cx), batch_id),
                        ),
                    ))
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded(theme.radius)
                            .bg(theme.muted.opacity(0.4))
                            .text_xs()
                            .child(SharedString::from(status_label)),
                    ),
            )
            .when_some(self.progress_value(), |panel, value| {
                panel.child(Progress::new("batch-progress").value(value))
            })
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("batch-copy-id")
                            .label(crate::i18n::t("batch.copyId", crate::i18n::locale(cx)))
                            .icon(IconName::ClipboardCopy)
                            .xsmall()
                            .ghost()
                            .disabled(self.batch_id.is_none())
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(id) = this.batch_id.clone() {
                                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(id));
                                    window.push_notification(
                                        Notification::info(crate::i18n::t(
                                            "common.copied",
                                            crate::i18n::locale(cx),
                                        )),
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("batch-poll")
                            .label(crate::i18n::t("batch.refresh", crate::i18n::locale(cx)))
                            .icon(IconName::RefreshCw)
                            .xsmall()
                            .ghost()
                            .disabled(self.batch_id.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.poll(cx))),
                    )
                    .child(
                        Button::new("batch-cancel")
                            .label(crate::i18n::t("batch.cancel", crate::i18n::locale(cx)))
                            .icon(IconName::Ban)
                            .xsmall()
                            .ghost()
                            .disabled(self.batch_id.is_none())
                            .on_click(cx.listener(Self::cancel)),
                    )
                    .child(
                        Button::new("batch-delete")
                            .label(crate::i18n::t("batch.delete", crate::i18n::locale(cx)))
                            .icon(IconName::Trash)
                            .xsmall()
                            .ghost()
                            .disabled(self.batch_id.is_none())
                            .on_click(cx.listener(Self::delete)),
                    )
                    .child(
                        Button::new("batch-auto")
                            .label(crate::i18n::t("batch.autoPoll", crate::i18n::locale(cx)))
                            .xsmall()
                            .ghost()
                            .selected(self.auto_poll)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.auto_poll = !this.auto_poll;
                                cx.notify();
                            })),
                    ),
            )
            .when_some(
                self.status.as_ref().map(|status| status.progress.clone()),
                |panel, progress| {
                    let locale = crate::i18n::locale(cx);
                    panel.child(kv_list(
                        vec![
                            (
                                crate::i18n::t("batch.total", locale).into(),
                                SharedString::from(progress.total.to_string()),
                            ),
                            (
                                crate::i18n::t("batch.processed", locale).into(),
                                SharedString::from(progress.processed.to_string()),
                            ),
                            (
                                crate::i18n::t("batch.succeeded", locale).into(),
                                SharedString::from(progress.succeeded.to_string()),
                            ),
                            (
                                crate::i18n::t("batch.failed", locale).into(),
                                SharedString::from(progress.failed.to_string()),
                            ),
                            (
                                crate::i18n::t("batch.buffered", locale).into(),
                                SharedString::from(progress.buffered.to_string()),
                            ),
                        ],
                        cx,
                    ))
                },
            )
            .when(!self.batches.is_empty(), |panel| {
                let locale = crate::i18n::locale(cx);
                panel.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(crate::i18n::t("batch.knownTasks", locale)),
                                )
                                .child(
                                    Button::new("batch-cancel-selected")
                                        .label(crate::i18n::t("batch.cancelSelected", locale))
                                        .xsmall()
                                        .ghost()
                                        .disabled(self.selected_batches.is_empty())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_selected(cx);
                                        })),
                                ),
                        )
                        .children(self.batches.iter().enumerate().map(|(ix, id)| {
                            let checked = self.selected_batches.contains(id);
                            let id_click = id.clone();
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new(("batch-select", ix))
                                        .label(if checked { "✓" } else { "" })
                                        .xsmall()
                                        .ghost()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.selected_batches.remove(&id_click) {
                                                this.selected_batches.insert(id_click.clone());
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child(SharedString::from(id.clone())),
                                )
                        })),
                )
            })
            .when_some(self.result.clone(), |panel, result| {
                let locale = crate::i18n::locale(cx);
                let counts = vec![
                    (
                        crate::i18n::t("batch.verticesInserted", locale).into(),
                        SharedString::from(result.vertices_inserted.to_string()),
                    ),
                    (
                        crate::i18n::t("batch.edgesInserted", locale).into(),
                        SharedString::from(result.edges_inserted.to_string()),
                    ),
                    (
                        crate::i18n::t("batch.verticesUpdated", locale).into(),
                        SharedString::from(result.vertices_updated.to_string()),
                    ),
                    (
                        crate::i18n::t("batch.edgesUpdated", locale).into(),
                        SharedString::from(result.edges_updated.to_string()),
                    ),
                    (
                        crate::i18n::t("batch.verticesDeleted", locale).into(),
                        SharedString::from(result.vertices_deleted.to_string()),
                    ),
                    (
                        crate::i18n::t("batch.edgesDeleted", locale).into(),
                        SharedString::from(result.edges_deleted.to_string()),
                    ),
                ];
                let total_errors = result.errors.len();
                let error_table: gpui_kit::AnyElement = if result.errors.is_empty() {
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(crate::i18n::t("batch.noErrors", locale))
                        .into_any_element()
                } else {
                    let rows = result
                        .errors
                        .iter()
                        .take(ERROR_ROWS_LIMIT)
                        .map(|error| {
                            vec![
                                Cell::muted(error.index.to_string()),
                                Cell::muted(error.item_type.to_string()),
                                Cell::new(error.error.clone()),
                            ]
                        })
                        .collect();
                    SimpleTable::new(
                        "batch-errors",
                        vec![
                            Column::new(crate::i18n::t("batch.errorIndex", locale)),
                            Column::new(crate::i18n::t("batch.errorType", locale)),
                            Column::new(crate::i18n::t("batch.errorMessage", locale)),
                        ],
                        rows,
                    )
                    .render(cx)
                };
                panel.child(
                    v_flex()
                        .gap_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child(crate::i18n::t("batch.resultTitle", locale)),
                        )
                        .child(kv_list(counts, cx))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(
                            SharedString::from(crate::i18n::tf(
                                "batch.errorsTitle",
                                locale,
                                total_errors,
                            )),
                        ))
                        .child(error_table)
                        .when(total_errors > ERROR_ROWS_LIMIT, |column| {
                            column.child(div().text_xs().text_color(theme.muted_foreground).child(
                                SharedString::from(crate::i18n::tf_args(
                                    "batch.errorsShown",
                                    locale,
                                    &[&ERROR_ROWS_LIMIT, &total_errors],
                                )),
                            ))
                        }),
                )
            })
            .when_some(self.status.clone(), |panel, status| {
                let value = serde_json::to_value(&status).unwrap_or(serde_json::Value::Null);
                panel.child(render_json_block(&value, cx))
            })
    }
}

impl Focusable for BatchPanel {
    fn focus_handle(&self, _cx: &App) -> gpui_kit::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for BatchPanel {}

impl gpui_kit::base::dock::Panel for BatchPanel {
    fn panel_name(&self) -> &'static str {
        Self::PANEL_NAME
    }
}

impl gpui_kit::component::dock::Panel for BatchPanel {
    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(crate::i18n::t("nav.batch", crate::i18n::locale(cx)).into())
    }
}

impl Render for BatchPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .id("batch-panel")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(panel_header(
                SharedString::from(crate::i18n::t("nav.batch", crate::i18n::locale(cx))),
                Some(SharedString::from(if self.busy {
                    crate::i18n::t("common.working", crate::i18n::locale(cx))
                } else {
                    crate::i18n::t("common.idle", crate::i18n::locale(cx))
                })),
                None,
                cx,
            ))
            .when_some(self.error.clone(), |panel, message| {
                panel.child(div().px(px(PAGE_PAD_X)).py(px(8.)).child(
                    gpui_kit::component::alert::Alert::error("batch-error", message).small(),
                ))
            })
            .when_some(self.message.clone(), |panel, message| {
                panel.child(
                    h_flex().flex_shrink_0().px_2().py_1().child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(selectable_text(message)),
                    ),
                )
            })
            .child(
                page_body("batch-body", cx).child(
                    page_column()
                        .child(self.render_form(cx))
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_sm().text_color(theme.foreground).child(
                                    SharedString::from(crate::i18n::t(
                                        "batch.items",
                                        crate::i18n::locale(cx),
                                    )),
                                ))
                                .child(
                                    div()
                                        .min_h(px(96.))
                                        .rounded(theme.radius)
                                        .border_1()
                                        .border_color(theme.border)
                                        .p_1()
                                        .child(Input::new(&self.items_text)),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Button::new("batch-load")
                                                .label(crate::i18n::t(
                                                    "batch.loadFile",
                                                    crate::i18n::locale(cx),
                                                ))
                                                .icon(IconName::FolderOpen)
                                                .xsmall()
                                                .disabled(self.busy)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.load_file(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("batch-add")
                                                .label(crate::i18n::t(
                                                    "batch.addItems",
                                                    crate::i18n::locale(cx),
                                                ))
                                                .icon(IconName::Plus)
                                                .xsmall()
                                                .disabled(self.busy)
                                                .on_click(cx.listener(Self::add_items)),
                                        )
                                        .child(
                                            Button::new("batch-execute")
                                                .label(crate::i18n::t(
                                                    "batch.execute",
                                                    crate::i18n::locale(cx),
                                                ))
                                                .icon(IconName::Play)
                                                .primary()
                                                .xsmall()
                                                .disabled(self.busy)
                                                .on_click(cx.listener(Self::execute)),
                                        ),
                                ),
                        )
                        .child(self.render_status(cx)),
                ),
            )
    }
}
