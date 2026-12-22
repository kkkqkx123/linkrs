use gpui_kit::assets::IconName;
use gpui_kit::base::dock::PanelEvent;
use gpui_kit::base::{Disableable as _, Selectable as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, ClickEvent, Context, Entity,
    EventEmitter, Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};

use crate::components::{confirm, form_row, panel_header, render_json_block, selectable_text};
use crate::services::{connection_service, transfer_service};

/// Import/export panel: server-side multipart import with status polling and
/// server-side export (`GET /v1/export`) saved through the file dialog.
pub struct TransferPanel {
    space: Entity<InputState>,
    format: Entity<InputState>,
    target_type: Entity<InputState>,
    target_name: Entity<InputState>,
    file_path: Entity<InputState>,
    export_query: Entity<InputState>,
    export_format_csv: bool,
    server_side_export: bool,
    save_path: Entity<InputState>,
    busy: bool,
    message: Option<SharedString>,
    error: Option<SharedString>,
    import_result: serde_json::Value,
    export_result: serde_json::Value,
    focus_handle: gpui_kit::FocusHandle,
}

impl TransferPanel {
    pub(crate) const PANEL_NAME: &'static str = "Transfer";

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = crate::state::AppState::global(cx);
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        let locale = crate::i18n::locale(cx);
        let space = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("transfer.space", locale))
        });
        let format = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("transfer.formatPlaceholder", locale))
        });
        format.update(cx, |field, cx| {
            field.set_value("csv", window, cx);
        });
        let target_type = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("transfer.targetTypeHint", locale))
        });
        target_type.update(cx, |field, cx| {
            field.set_value("vertex", window, cx);
        });
        let target_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("transfer.targetNameHint", locale))
        });
        let file_path = cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/data.csv"));
        let export_query =
            cx.new(|cx| InputState::new(window, cx).placeholder("MATCH (v) RETURN v LIMIT 100"));
        let save_path = cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/export.csv"));
        Self {
            space,
            format,
            target_type,
            target_name,
            file_path,
            export_query,
            export_format_csv: true,
            server_side_export: false,
            save_path,
            busy: false,
            message: None,
            error: None,
            import_result: serde_json::Value::Null,
            export_result: serde_json::Value::Null,
            focus_handle: cx.focus_handle(),
        }
    }

    fn text(field: &Entity<InputState>, cx: &App) -> String {
        field.read(cx).value().trim().to_string()
    }

    fn import(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let space = Self::text(&self.space, cx);
        let format = Self::text(&self.format, cx);
        let target_type = Self::text(&self.target_type, cx);
        let target_name = Self::text(&self.target_name, cx);
        let file_path = Self::text(&self.file_path, cx);
        if space.is_empty() || target_name.is_empty() || file_path.is_empty() {
            self.error = Some(crate::i18n::t("transfer.required", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        }
        let bytes = match std::fs::read(&file_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.error = Some(
                    crate::i18n::tf_args(
                        "transfer.cannotRead",
                        crate::i18n::locale(cx),
                        &[&file_path, &error],
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
        };
        let file_name = std::path::Path::new(&file_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("upload.dat")
            .to_string();

        self.busy = true;
        self.error = None;
        cx.notify();
        let task = transfer_service::import_file(
            cx,
            transfer_service::ImportRequest {
                space,
                format,
                target_type,
                target_name,
                batch_size: None,
                file_name: file_name.clone(),
                file_bytes: bytes,
            },
        );
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match outcome {
                    Ok(value) => {
                        this.import_result = value.clone();
                        // Follow up with a status poll when the server hands
                        // back a job id so the user sees the final state.
                        let job_id = value
                            .get("job_id")
                            .or_else(|| value.get("jobId"))
                            .and_then(|id| id.as_str())
                            .map(str::to_string);
                        this.message = Some(
                            crate::i18n::tf(
                                "transfer.uploaded",
                                crate::i18n::locale(cx),
                                &file_name,
                            )
                            .into(),
                        );
                        drop(value);
                        if let Some(job_id) = job_id {
                            this.poll_import(&job_id, cx);
                        }
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn poll_import(&mut self, job_id: &str, cx: &mut Context<Self>) {
        let task = transfer_service::import_status(cx, job_id);
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                match outcome {
                    Ok(value) => {
                        this.import_result = value;
                    }
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn export(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let query = Self::text(&self.export_query, cx);
        let save_path = Self::text(&self.save_path, cx);
        if query.is_empty() || save_path.is_empty() {
            self.error =
                Some(crate::i18n::t("transfer.exportRequired", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        }
        let format = if self.export_format_csv {
            "csv"
        } else {
            "jsonl"
        };
        if self.server_side_export {
            self.export_via_server_task(&query, format, &save_path, cx);
            return;
        }
        // Confirm the destination is writable before hitting the server.
        let receiver = cx.prompt_for_new_path(
            &std::path::PathBuf::from(&save_path)
                .parent()
                .map(|parent| parent.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from(".")),
            Some(
                std::path::Path::new(&save_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("export.csv"),
            ),
        );

        self.busy = true;
        self.error = None;
        cx.notify();
        let task = transfer_service::export_bytes(cx, &query, format, None);
        cx.spawn_in(window, async move |this, cx| {
            let bytes = task.await;
            let path = receiver.await;
            _ = this.update_in(cx, |this, _, cx| {
                this.busy = false;
                match (bytes, path) {
                    (Ok(bytes), Ok(Ok(Some(path)))) => match std::fs::write(&path, &bytes) {
                        Ok(()) => {
                            crate::settings::record_export(
                                cx,
                                &path.display().to_string(),
                                bytes.len() as u64,
                            );
                            this.export_result = serde_json::json!({
                                "path": path.display().to_string(),
                                "bytes": bytes.len(),
                            });
                            this.message = Some(
                                crate::i18n::tf_args(
                                    "transfer.exported",
                                    crate::i18n::locale(cx),
                                    &[&bytes.len(), &path.display()],
                                )
                                .into(),
                            );
                        }
                        Err(error) => {
                            this.error = Some(
                                crate::i18n::tf(
                                    "transfer.cannotWrite",
                                    crate::i18n::locale(cx),
                                    error,
                                )
                                .into(),
                            );
                        }
                    },
                    (Err(error), _) => {
                        this.error = Some(error.to_string().into());
                    }
                    _ => {
                        this.message = Some(
                            crate::i18n::t("transfer.exportCancelled", crate::i18n::locale(cx))
                                .into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Server-side export that writes straight to `save_path` without a
    /// file dialog; the client task streams `GET /v1/export` into the file.
    fn export_via_server_task(
        &mut self,
        query: &str,
        format: &str,
        save_path: &str,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.error = None;
        cx.notify();
        let task = transfer_service::export_to_file(cx, query, format, None, save_path);
        let save_path = save_path.to_string();
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match outcome {
                    Ok(bytes) => {
                        crate::settings::record_export(cx, &save_path, bytes as u64);
                        this.export_result = serde_json::json!({
                            "path": save_path,
                            "bytes": bytes,
                        });
                        this.message = Some(
                            crate::i18n::tf_args(
                                "transfer.exported",
                                crate::i18n::locale(cx),
                                &[&bytes, &save_path],
                            )
                            .into(),
                        );
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_import(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_2()
            .p_3()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(SharedString::from(crate::i18n::t(
                        "transfer.serverImport",
                        crate::i18n::locale(cx),
                    ))),
            )
            .child(form_row(
                crate::i18n::t("transfer.space", crate::i18n::locale(cx)),
                self.space.clone(),
                cx,
            ))
            .child(form_row(
                crate::i18n::t("transfer.format", crate::i18n::locale(cx)),
                self.format.clone(),
                cx,
            ))
            .child(form_row(
                crate::i18n::t("transfer.targetType", crate::i18n::locale(cx)),
                self.target_type.clone(),
                cx,
            ))
            .child(form_row(
                crate::i18n::t("transfer.targetName", crate::i18n::locale(cx)),
                self.target_name.clone(),
                cx,
            ))
            .child(form_row(
                crate::i18n::t("transfer.localFile", crate::i18n::locale(cx)),
                self.file_path.clone(),
                cx,
            ))
            .child(
                Button::new("transfer-import")
                    .label(crate::i18n::t(
                        "transfer.uploadImport",
                        crate::i18n::locale(cx),
                    ))
                    .icon(IconName::Upload)
                    .primary()
                    .xsmall()
                    .disabled(self.busy)
                    .on_click(cx.listener(Self::import)),
            )
            .when(!self.import_result.is_null(), |panel| {
                panel.child(render_json_block(&self.import_result, cx))
            })
    }

    fn render_export(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let csv = self.export_format_csv;
        let server_side = self.server_side_export;
        v_flex()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(SharedString::from(crate::i18n::t(
                        "transfer.serverExport",
                        crate::i18n::locale(cx),
                    ))),
            )
            .child(form_row(
                crate::i18n::t("transfer.query", crate::i18n::locale(cx)),
                self.export_query.clone(),
                cx,
            ))
            .child(form_row(
                crate::i18n::t("transfer.saveAs", crate::i18n::locale(cx)),
                self.save_path.clone(),
                cx,
            ))
            .child(gpui_kit::component::h_flex().gap_1().children(
                ["csv", "jsonl"].into_iter().map(|candidate| {
                    let active = (candidate == "csv") == csv;
                    Button::new(format!("transfer-format-{candidate}"))
                        .label(candidate)
                        .xsmall()
                        .selected(active)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.export_format_csv = candidate == "csv";
                            cx.notify();
                        }))
                }),
            ))
            .child(
                gpui_kit::component::h_flex().gap_1().children(
                    [
                        (
                            "bytes",
                            crate::i18n::t("transfer.modeBytes", crate::i18n::locale(cx)),
                        ),
                        (
                            "server",
                            crate::i18n::t("transfer.modeServer", crate::i18n::locale(cx)),
                        ),
                    ]
                    .into_iter()
                    .map(|(mode, label)| {
                        let active = (mode == "server") == server_side;
                        Button::new(format!("transfer-mode-{mode}"))
                            .label(label)
                            .xsmall()
                            .selected(active)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.server_side_export = mode == "server";
                                cx.notify();
                            }))
                    }),
                ),
            )
            .child(
                Button::new("transfer-export")
                    .label(if server_side {
                        crate::i18n::t("transfer.exportViaServer", crate::i18n::locale(cx))
                    } else {
                        crate::i18n::t("transfer.exportToFile", crate::i18n::locale(cx))
                    })
                    .icon(IconName::Download)
                    .xsmall()
                    .disabled(self.busy)
                    .on_click(cx.listener(Self::export)),
            )
            .when(!self.export_result.is_null(), |panel| {
                panel.child(render_json_block(&self.export_result, cx))
            })
    }

    /// Local export history: newest first with path, time and size, plus a
    /// confirmed clear action.
    fn render_export_records(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = crate::i18n::locale(cx);
        let records = crate::settings::global(cx).export_records;
        v_flex()
            .gap_1()
            .p_3()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(crate::i18n::t("transfer.exportRecords", locale)),
                    )
                    .child(
                        Button::new("transfer-clear-records")
                            .label(crate::i18n::t("transfer.clearRecords", locale))
                            .xsmall()
                            .ghost()
                            .disabled(records.is_empty())
                            .on_click(cx.listener(move |_, _, window, cx| {
                                let title = crate::i18n::t("transfer.clearRecordsTitle", locale)
                                    .to_string();
                                let description =
                                    crate::i18n::t("transfer.clearRecordsConfirm", locale)
                                        .to_string();
                                let label =
                                    crate::i18n::t("transfer.clearRecords", locale).to_string();
                                confirm(window, cx, title, description, label, true, |_, cx| {
                                    crate::settings::clear_exports(cx);
                                });
                            })),
                    ),
            )
            .when(records.is_empty(), |panel| {
                panel.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(crate::i18n::t("transfer.noRecords", locale)),
                )
            })
            .children(records.into_iter().map(|record| {
                h_flex()
                    .items_center()
                    .gap_3()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .w(px(150.))
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(format_timestamp(record.at_ms))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(selectable_text(record.path)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(format_bytes(record.bytes))),
                    )
            }))
    }
}

/// Format an epoch millisecond timestamp as UTC `YYYY-MM-DD HH:MM:SS`.
fn format_timestamp(at_ms: u64) -> String {
    let total_seconds = at_ms / 1000;
    let days = (total_seconds / 86_400) as i64;
    let seconds_of_day = total_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Convert days since the Unix epoch into a civil `(year, month, day)`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// Human-readable byte size.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

impl Focusable for TransferPanel {
    fn focus_handle(&self, _cx: &App) -> gpui_kit::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for TransferPanel {}

impl gpui_kit::base::dock::Panel for TransferPanel {
    fn panel_name(&self) -> &'static str {
        Self::PANEL_NAME
    }
}

impl gpui_kit::component::dock::Panel for TransferPanel {
    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(crate::i18n::t("nav.transfer", crate::i18n::locale(cx)).into())
    }
}

impl Render for TransferPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .id("transfer-panel")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(panel_header(
                SharedString::from(crate::i18n::t("nav.transfer", crate::i18n::locale(cx))),
                Some(SharedString::from(if self.busy {
                    crate::i18n::t("common.working", crate::i18n::locale(cx))
                } else {
                    crate::i18n::t("common.idle", crate::i18n::locale(cx))
                })),
                None,
                cx,
            ))
            .when_some(self.error.clone(), |panel, message| {
                panel.child(div().px(px(20.)).py(px(8.)).child(
                    gpui_kit::component::alert::Alert::error("transfer-error", message).small(),
                ))
            })
            .when_some(self.message.clone(), |panel, message| {
                panel.child(
                    gpui_kit::component::h_flex()
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(selectable_text(message)),
                        ),
                )
            })
            .child(
                div()
                    .id("transfer-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.render_import(cx))
                    .child(self.render_export(cx))
                    .child(self.render_export_records(window, cx)),
            )
    }
}
