use std::collections::VecDeque;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::dock::PanelEvent;
use gpui_kit::base::{Disableable as _, Selectable as _};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::chart::AreaChart;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::{
    div, linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, App, AppContext as _,
    Context, Entity, EventEmitter, Focusable, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use linkrs_client::ClientError;

use crate::components::{
    card, card_body, card_head, card_stack, form_row, kpi_grid, kv_list, page_body, page_column,
    panel_header, render_json_block, skeleton_rows, Kpi, Tone,
};
use crate::i18n::t;
use crate::services::{
    config_service, fulltext_service, monitoring_service, query_service, stats_service,
    vector_service,
};
use crate::settings;

/// Seconds between monitoring polls when auto-refresh is on.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Points kept per chart series (covers one hour at a five-second cadence).
const MAX_POINTS: usize = 720;
/// Audit rows shown per page in the local maintenance log card.
const AUDIT_PAGE_SIZE: usize = 10;

/// Window of monitoring history shown in the charts.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TimeRange {
    #[default]
    Live,
    FiveMinutes,
    FifteenMinutes,
    OneHour,
}

impl TimeRange {
    fn window(self) -> Duration {
        match self {
            Self::Live => Duration::from_secs(60),
            Self::FiveMinutes => Duration::from_secs(300),
            Self::FifteenMinutes => Duration::from_secs(900),
            Self::OneHour => Duration::from_secs(3_600),
        }
    }

    fn label_key(self) -> &'static str {
        match self {
            Self::Live => "monitoring.rangeLive",
            Self::FiveMinutes => "monitoring.range5m",
            Self::FifteenMinutes => "monitoring.range15m",
            Self::OneHour => "monitoring.range1h",
        }
    }
}

#[derive(Clone, Copy)]
enum ThresholdKind {
    Cpu,
    Memory,
    Slow,
}

#[derive(Clone)]
struct MetricPoint {
    index: usize,
    value: f64,
    at: std::time::Instant,
}

/// Monitoring panel: overview/system/query/database snapshots with polled
/// QPS and latency charts plus the raw JSON payload.
pub struct MonitoringPanel {
    auto_refresh: bool,
    generation: u64,
    loading: bool,
    time_range: TimeRange,
    stream_live: bool,
    last_snapshot_at: Option<std::time::Instant>,
    audit_page: usize,
    message: Option<SharedString>,
    qps: VecDeque<MetricPoint>,
    latency: VecDeque<MetricPoint>,
    overview: serde_json::Value,
    system: serde_json::Value,
    queries: serde_json::Value,
    database: serde_json::Value,
    search: serde_json::Value,
    freeze: serde_json::Value,
    session: serde_json::Value,
    migration: serde_json::Value,
    retrieval: serde_json::Value,
    confirm_freeze: bool,
    cpu_threshold: Entity<InputState>,
    mem_threshold: Entity<InputState>,
    slow_threshold: Entity<InputState>,
    cpu_enabled: bool,
    mem_enabled: bool,
    slow_enabled: bool,
    portrait_trace: Option<String>,
    portrait: serde_json::Value,
    portrait_loading: bool,
    focus_handle: gpui_kit::FocusHandle,
}

impl MonitoringPanel {
    pub(crate) const PANEL_NAME: &'static str = "Monitoring";

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = crate::state::AppState::global(cx);
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        let saved = settings::global(cx);
        let cpu_limit = saved.monitor_cpu_limit;
        let mem_limit = saved.monitor_mem_limit;
        let slow_limit = saved.monitor_slow_ms;
        let cpu_threshold = cx.new(|cx| InputState::new(window, cx).placeholder("80"));
        cpu_threshold.update(cx, |field, cx| {
            field.set_value(format!("{cpu_limit:.0}"), window, cx);
        });
        let mem_threshold = cx.new(|cx| InputState::new(window, cx).placeholder("80"));
        mem_threshold.update(cx, |field, cx| {
            field.set_value(format!("{mem_limit:.0}"), window, cx);
        });
        let slow_threshold = cx.new(|cx| InputState::new(window, cx).placeholder("100"));
        slow_threshold.update(cx, |field, cx| {
            field.set_value(format!("{slow_limit:.0}"), window, cx);
        });
        let mut panel = Self {
            auto_refresh: true,
            generation: 0,
            loading: false,
            time_range: TimeRange::Live,
            stream_live: false,
            last_snapshot_at: None,
            audit_page: 1,
            message: None,
            qps: VecDeque::with_capacity(MAX_POINTS),
            latency: VecDeque::with_capacity(MAX_POINTS),
            overview: serde_json::Value::Null,
            system: serde_json::Value::Null,
            queries: serde_json::Value::Null,
            database: serde_json::Value::Null,
            search: serde_json::Value::Null,
            freeze: serde_json::Value::Null,
            session: serde_json::Value::Null,
            migration: serde_json::Value::Null,
            retrieval: serde_json::Value::Null,
            confirm_freeze: false,
            cpu_threshold,
            mem_threshold,
            slow_threshold,
            cpu_enabled: saved.monitor_cpu_enabled,
            mem_enabled: saved.monitor_mem_enabled,
            slow_enabled: saved.monitor_slow_enabled,
            portrait_trace: None,
            portrait: serde_json::Value::Null,
            portrait_loading: false,
            focus_handle: cx.focus_handle(),
        };
        // Persist numeric thresholds when their field loses focus and record
        // the edit in the local audit log.
        cx.subscribe(&panel.cpu_threshold, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Blur) {
                this.persist_threshold(ThresholdKind::Cpu, cx);
            }
        })
        .detach();
        cx.subscribe(&panel.mem_threshold, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Blur) {
                this.persist_threshold(ThresholdKind::Memory, cx);
            }
        })
        .detach();
        cx.subscribe(&panel.slow_threshold, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Blur) {
                this.persist_threshold(ThresholdKind::Slow, cx);
            }
        })
        .detach();
        panel.refresh(cx);
        panel.spawn_loop(cx);
        panel.spawn_stream(window, cx);
        panel
    }

    /// Follow the server statistics stream; falls back to the polling loop
    /// when the channel closes or cannot be created.
    fn spawn_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut receiver) = monitoring_service::stream(cx) else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            while let Some(snapshot) = receiver.recv().await {
                let alive = this
                    .update(cx, |this, cx| {
                        if this.auto_refresh {
                            this.overview = snapshot;
                            this.stream_live = true;
                            this.last_snapshot_at = Some(std::time::Instant::now());
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
            _ = this.update(cx, |this, cx| {
                this.stream_live = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn persist_threshold(&mut self, kind: ThresholdKind, cx: &mut Context<Self>) {
        let locale = crate::i18n::locale(cx);
        let empty = t("common.emptyValue", locale);
        match kind {
            ThresholdKind::Cpu => {
                let value = self.threshold(&self.cpu_threshold, cx, 80.0);
                settings::update(cx, |settings| settings.monitor_cpu_limit = value);
                let summary = crate::i18n::tf(
                    "monitoring.auditCpu",
                    locale,
                    crate::format::number(Some(value), 0, empty),
                );
                settings::append_audit(cx, "threshold", summary);
            }
            ThresholdKind::Memory => {
                let value = self.threshold(&self.mem_threshold, cx, 80.0);
                settings::update(cx, |settings| settings.monitor_mem_limit = value);
                let summary = crate::i18n::tf(
                    "monitoring.auditMemory",
                    locale,
                    crate::format::number(Some(value), 0, empty),
                );
                settings::append_audit(cx, "threshold", summary);
            }
            ThresholdKind::Slow => {
                let value = self.threshold(&self.slow_threshold, cx, 100.0);
                settings::update(cx, |settings| settings.monitor_slow_ms = value);
                let summary = crate::i18n::tf(
                    "monitoring.auditSlow",
                    locale,
                    crate::format::number(Some(value), 0, empty),
                );
                settings::append_audit(cx, "threshold", summary);
            }
        }
    }

    /// Background poll loop: each generation bump restarts the cadence so a
    /// dropped panel stops polling through its dead weak handle.
    fn spawn_loop(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let view = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| loop {
            cx.background_executor().timer(POLL_INTERVAL).await;
            let alive = view
                .update(cx, |this, cx| {
                    if this.generation != generation || !this.auto_refresh {
                        return false;
                    }
                    this.refresh(cx);
                    true
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
        })
        .detach();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();

        let overview = monitoring_service::overview(cx);
        let system = monitoring_service::system(cx);
        let queries = monitoring_service::query_stats(cx);
        let database = monitoring_service::database(cx);
        let search = stats_service::search(cx);
        let freeze = stats_service::freeze(cx);
        let session = stats_service::session(cx);
        let migration = stats_service::migration(cx);
        let config = config_service::get(cx);
        let vector_indexes = vector_service::list_indexes(cx);
        let fulltext_inconsistent = fulltext_service::list_inconsistent(cx);

        cx.spawn(async move |this, cx| {
            let overview = overview.await;
            let system = system.await;
            let queries = queries.await;
            let database = database.await;
            let search = search.await;
            let freeze = freeze.await;
            let session = session
                .await
                .map(|stats| serde_json::to_value(&stats).unwrap_or(serde_json::Value::Null));
            let migration = migration.await;
            let config = config.await.ok();
            let vector_indexes = vector_indexes.await.ok();
            let fulltext_inconsistent = fulltext_inconsistent.await.ok();
            this.update(cx, |this, cx| {
                this.loading = false;
                let mut failed: Option<String> = None;
                match overview {
                    Ok(value) => this.overview = value,
                    Err(error) => {
                        let text = crate::error_report::inline_error(&error, cx).to_string();
                        if !matches!(error, ClientError::QueryCancelled) {
                            failed = Some(text);
                        }
                    }
                }
                match system {
                    Ok(value) => this.system = value,
                    Err(error) => {
                        let text = crate::error_report::inline_error(&error, cx).to_string();
                        if failed.is_none() && !matches!(error, ClientError::QueryCancelled) {
                            failed = Some(text);
                        }
                    }
                }
                match queries {
                    Ok(value) => {
                        push_point(&mut this.qps, pick(&value, &["qps", "queries_per_second"]));
                        push_point(
                            &mut this.latency,
                            pick(&value, &["avg_latency_ms", "p99_latency_ms", "latency_ms"]),
                        );
                        this.queries = value;
                    }
                    Err(error) => {
                        let text = crate::error_report::inline_error(&error, cx).to_string();
                        if failed.is_none() && !matches!(error, ClientError::QueryCancelled) {
                            failed = Some(text);
                        }
                    }
                }
                match database {
                    Ok(value) => this.database = value,
                    Err(error) => {
                        let text = crate::error_report::inline_error(&error, cx).to_string();
                        if failed.is_none() && !matches!(error, ClientError::QueryCancelled) {
                            failed = Some(text);
                        }
                    }
                }
                // Best-effort extras: a failing section keeps its previous
                // payload instead of failing the whole refresh.
                if let Ok(value) = search {
                    this.search = value;
                }
                if let Ok(value) = freeze {
                    this.freeze = value;
                }
                if let Ok(value) = session {
                    this.session = value;
                }
                if let Ok(value) = migration {
                    this.migration = value;
                }
                this.retrieval = retrieval_snapshot(
                    config.as_ref(),
                    vector_indexes.as_ref(),
                    fulltext_inconsistent.as_ref(),
                    crate::i18n::locale(cx),
                );
                if let Some(error) = failed.as_deref() {
                    this.message = Some(crate::error_report::bounded_detail(error));
                } else {
                    this.message = None;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn trigger_freeze(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_freeze = false;
        let task = stats_service::trigger_freeze(cx);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, _window, cx| {
                match outcome {
                    Ok(value) => {
                        this.freeze = value;
                        let audit = crate::i18n::t(
                            "monitoring.auditFreezeTriggered",
                            crate::i18n::locale(cx),
                        )
                        .to_string();
                        settings::append_audit(cx, "freeze", audit);
                        this.message = Some(
                            crate::i18n::t("monitoring.freezeTriggered", crate::i18n::locale(cx))
                                .into(),
                        );
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.message, &error, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn threshold(&self, field: &Entity<InputState>, cx: &App, default: f64) -> f64 {
        field
            .read(cx)
            .value()
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| *value > 0.0)
            .unwrap_or(default)
    }

    /// Slow queries at or above the configured millisecond threshold.
    /// A disabled threshold keeps every reported row instead of filtering.
    fn slow_rows(&self, cx: &App) -> Vec<(String, i64, String, f64, String)> {
        let min_ms = if self.slow_enabled {
            let default = settings::global(cx).monitor_slow_ms;
            self.threshold(&self.slow_threshold, cx, default)
        } else {
            0.0
        };
        self.queries
            .get("slow_queries")
            .and_then(|rows| rows.as_array())
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let duration = row.get("duration_ms")?.as_f64()?;
                        if duration < min_ms {
                            return None;
                        }
                        Some((
                            row.get("trace_id")?.as_str()?.to_string(),
                            row.get("session_id")?.as_i64().unwrap_or(0),
                            row.get("query")?.as_str().unwrap_or("").to_string(),
                            duration,
                            row.get("status")?.as_str().unwrap_or("").to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Fetch the server portrait for one slow-query trace.
    fn view_portrait(&mut self, window: &mut Window, cx: &mut Context<Self>, trace_id: String) {
        self.portrait_trace = Some(trace_id.clone());
        self.portrait_loading = true;
        cx.notify();
        let task = query_service::profile(cx, &trace_id);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, move |this, _window, cx| {
                this.portrait_loading = false;
                match outcome {
                    Ok(detail) => {
                        this.portrait =
                            serde_json::to_value(&detail).unwrap_or(serde_json::Value::Null);
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.message, &error, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_chart(
        &self,
        title: &str,
        unit: &str,
        points: &VecDeque<MetricPoint>,
        color: Hsla,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let data: Vec<MetricPoint> = slice_range(points, self.time_range);
        let current = data.last().map(|point| point.value).unwrap_or(0.0);
        card(cx)
            .flex_1()
            .min_w(px(280.))
            .child(
                h_flex()
                    .h(px(crate::metrics::CARD_HEAD_H))
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px(px(crate::metrics::CARD_PAD))
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(div().size(px(8.)).rounded_full().bg(color))
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().foreground)
                                    .child(SharedString::from(title.to_string())),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(color)
                            .child(SharedString::from(format!("{current:.2} {unit}"))),
                    ),
            )
            .child(
                div().p_3().child(
                    AreaChart::new(data)
                        .x(|point| point.index.to_string())
                        .y(|point| point.value)
                        .stroke(color)
                        .fill(linear_gradient(
                            0.,
                            linear_color_stop(color.opacity(0.4), 1.),
                            linear_color_stop(cx.theme().popover.opacity(0.1), 0.),
                        ))
                        .tick_margin(15)
                        .tooltip_title(|point| SharedString::from(point.index.to_string()))
                        .tooltip_value({
                            let unit = unit.to_string();
                            move |_, _, value| SharedString::from(format!("{value:.2} {unit}"))
                        }),
                ),
            )
    }

    fn render_slow_queries(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let rows = self.slow_rows(cx);
        let mut section = v_flex().gap_2();
        if rows.is_empty() {
            section = section.child(div().text_xs().text_color(theme.muted_foreground).child(
                crate::i18n::t("monitoring.noSlowQueries", crate::i18n::locale(cx)),
            ));
        } else {
            section = section.child(v_flex().gap_1().children(rows.into_iter().enumerate().map(
                |(ix, (trace_id, session_id, query, duration, status))| {
                    let label = trace_id.clone();
                    let selected = self.portrait_trace.as_deref() == Some(trace_id.as_str());
                    let summary = if query.chars().count() > 80 {
                        format!("{}…", query.chars().take(80).collect::<String>())
                    } else {
                        query
                    };
                    h_flex()
                        .id(("slow-row", ix))
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(if selected { theme.info } else { theme.border })
                        .child(div().text_xs().text_color(theme.foreground).child(
                            SharedString::from(format!(
                                "{duration:.1}ms · session {session_id} · {status}"
                            )),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(summary)),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.view_portrait(window, cx, label.clone());
                        }))
                },
            )));
        }
        if self.portrait_trace.is_some() {
            let title = self
                .portrait_trace
                .clone()
                .map(|trace| {
                    crate::i18n::tf("monitoring.portraitTitle", crate::i18n::locale(cx), trace)
                })
                .unwrap_or_default();
            section = section.child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(SharedString::from(title)),
                            )
                            .child(
                                Button::new("portrait-copy-trace")
                                    .label(t("monitoring.copyTrace", crate::i18n::locale(cx)))
                                    .icon(IconName::ClipboardCopy)
                                    .xsmall()
                                    .ghost()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(trace) = this.portrait_trace.clone() {
                                            cx.write_to_clipboard(
                                                gpui_kit::ClipboardItem::new_string(trace),
                                            );
                                            window.push_notification(
                                                Notification::info(t(
                                                    "common.copied",
                                                    crate::i18n::locale(cx),
                                                )),
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    )
                    .child(if self.portrait_loading {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(crate::i18n::t(
                                "monitoring.loadingPortrait",
                                crate::i18n::locale(cx),
                            ))
                            .into_any_element()
                    } else {
                        render_json_block(&self.portrait, cx).into_any_element()
                    }),
            );
        }
        section
    }

    /// Persist one threshold switch and mirror it into the panel state.
    fn set_cpu_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.cpu_enabled = enabled;
        settings::update(cx, |settings| settings.monitor_cpu_enabled = enabled);
        cx.notify();
    }

    fn set_mem_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.mem_enabled = enabled;
        settings::update(cx, |settings| settings.monitor_mem_enabled = enabled);
        cx.notify();
    }

    fn set_slow_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.slow_enabled = enabled;
        settings::update(cx, |settings| settings.monitor_slow_enabled = enabled);
        cx.notify();
    }

    fn render_thresholds(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = crate::i18n::locale(cx);
        let cpu = pick(&self.system, &["cpu_usage_percent"]);
        let mem_ratio = self
            .system
            .get("memory_usage")
            .and_then(|usage| {
                let used = usage.get("used_bytes")?.as_f64()?;
                let total = usage.get("total_bytes")?.as_f64()?;
                (total > 0.0).then(|| used / total * 100.0)
            })
            .or_else(|| pick(&self.system, &["memory_usage_percent"]));
        let saved = settings::global(cx);
        let cpu_limit = self.threshold(&self.cpu_threshold, cx, saved.monitor_cpu_limit);
        let mem_limit = self.threshold(&self.mem_threshold, cx, saved.monitor_mem_limit);
        let mut exceeded = Vec::new();
        if self.cpu_enabled && cpu.map(|value| value > cpu_limit).unwrap_or(false) {
            exceeded.push(crate::i18n::tf_args(
                "monitoring.thresholdCpuExceeded",
                locale,
                &[
                    &format!("{:.1}", cpu.unwrap_or(0.0)),
                    &format!("{cpu_limit:.0}"),
                ],
            ));
        }
        if self.mem_enabled && mem_ratio.map(|value| value > mem_limit).unwrap_or(false) {
            exceeded.push(crate::i18n::tf_args(
                "monitoring.thresholdMemoryExceeded",
                locale,
                &[
                    &format!("{:.1}", mem_ratio.unwrap_or(0.0)),
                    &format!("{mem_limit:.0}"),
                ],
            ));
        }
        let cpu_enabled = self.cpu_enabled;
        let mem_enabled = self.mem_enabled;
        let slow_enabled = self.slow_enabled;
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_3()
            .flex_wrap()
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Switch::new("monitor-cpu-enabled")
                            .checked(cpu_enabled)
                            .accessibility_label(t("monitoring.cpuEnabled", locale))
                            .on_change(cx.listener(|this, enabled: &bool, _, cx| {
                                this.set_cpu_enabled(*enabled, cx);
                            })),
                    )
                    .child(form_row(
                        t("monitoring.cpuThreshold", locale),
                        self.cpu_threshold.clone(),
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Switch::new("monitor-mem-enabled")
                            .checked(mem_enabled)
                            .accessibility_label(t("monitoring.memEnabled", locale))
                            .on_change(cx.listener(|this, enabled: &bool, _, cx| {
                                this.set_mem_enabled(*enabled, cx);
                            })),
                    )
                    .child(form_row(
                        t("monitoring.memThreshold", locale),
                        self.mem_threshold.clone(),
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Switch::new("monitor-slow-enabled")
                            .checked(slow_enabled)
                            .accessibility_label(t("monitoring.slowEnabled", locale))
                            .on_change(cx.listener(|this, enabled: &bool, _, cx| {
                                this.set_slow_enabled(*enabled, cx);
                            })),
                    )
                    .child(form_row(
                        t("monitoring.slowMs", locale),
                        self.slow_threshold.clone(),
                        cx,
                    )),
            )
            .when(!exceeded.is_empty(), |row| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(SharedString::from(exceeded.join(" · "))),
                )
            })
    }

    /// One card holding a titled structured payload.
    fn section_card(
        &self,
        title: &str,
        value: &serde_json::Value,
        cx: &Context<Self>,
    ) -> gpui_kit::AnyElement {
        card(cx)
            .child(card_head(title.to_string(), None, cx))
            .child(
                card_body(crate::settings::global(cx).density.is_dense())
                    .child(render_json_block(value, cx)),
            )
            .into_any_element()
    }

    /// Card listing the scalar fields of a payload as key/value rows; nested
    /// values fall back to the structured block renderer.
    fn scalar_card(
        &self,
        title: &str,
        value: &serde_json::Value,
        cx: &Context<Self>,
    ) -> gpui_kit::AnyElement {
        if value.is_null() {
            return self.section_card(title, value, cx);
        }
        let rows = scalar_kv_rows(value, crate::i18n::locale(cx));
        if rows.is_empty() {
            return self.section_card(title, value, cx);
        }
        card(cx)
            .child(card_head(title.to_string(), None, cx))
            .child(
                card_body(crate::settings::global(cx).density.is_dense()).child(kv_list(rows, cx)),
            )
            .into_any_element()
    }

    fn render_freeze(&self, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let locale = crate::i18n::locale(cx);
        if self.freeze.is_null() {
            return render_json_block(&self.freeze, cx);
        }
        let rows = vec![
            (
                SharedString::from(t("monitoring.freezeEnabled", locale)),
                SharedString::from(scalar_text(&self.freeze, &["enabled"], locale)),
            ),
            (
                SharedString::from(t("monitoring.freezeCount", locale)),
                SharedString::from(scalar_text(&self.freeze, &["freeze_count"], locale)),
            ),
            (
                SharedString::from(t("monitoring.freezeLastDuration", locale)),
                SharedString::from(scalar_text(
                    &self.freeze,
                    &["last_freeze_duration_ms"],
                    locale,
                )),
            ),
            (
                SharedString::from(t("monitoring.freezeTotalFrozen", locale)),
                SharedString::from(scalar_text(&self.freeze, &["total_frozen_edges"], locale)),
            ),
            (
                SharedString::from(t("monitoring.freezePendingDelta", locale)),
                SharedString::from(scalar_text(&self.freeze, &["current_delta_edges"], locale)),
            ),
            (
                SharedString::from(t("monitoring.freezeMessage", locale)),
                SharedString::from(scalar_text(&self.freeze, &["message", "status"], locale)),
            ),
        ];
        kv_list(rows, cx).into_any_element()
    }

    fn render_retrieval(&self, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let locale = crate::i18n::locale(cx);
        if self.retrieval.is_null() {
            return render_json_block(&self.retrieval, cx);
        }
        let field = |section: &str, key: &str| -> String {
            self.retrieval
                .get(section)
                .and_then(|value| value.get(key))
                .map(|value| match value {
                    serde_json::Value::String(text) => text.clone(),
                    serde_json::Value::Null => {
                        crate::i18n::t("common.emptyValue", locale).to_string()
                    }
                    other => other.to_string(),
                })
                .unwrap_or_else(|| crate::i18n::t("common.emptyValue", locale).to_string())
        };
        let rows = vec![
            (
                SharedString::from(t("monitoring.retrievalVectorEnabled", locale)),
                SharedString::from(field("vector", "enabled")),
            ),
            (
                SharedString::from(t("monitoring.retrievalVectorEngine", locale)),
                SharedString::from(field("vector", "engine")),
            ),
            (
                SharedString::from(t("monitoring.retrievalVectorIndexes", locale)),
                SharedString::from(field("vector", "index_count")),
            ),
            (
                SharedString::from(t("monitoring.retrievalVectorProbe", locale)),
                SharedString::from(field("vector", "probe")),
            ),
            (
                SharedString::from(t("monitoring.retrievalFulltextEnabled", locale)),
                SharedString::from(field("fulltext", "enabled")),
            ),
            (
                SharedString::from(t("monitoring.retrievalFulltextInconsistent", locale)),
                SharedString::from(field("fulltext", "inconsistent_count")),
            ),
            (
                SharedString::from(t("monitoring.retrievalFulltextProbe", locale)),
                SharedString::from(field("fulltext", "probe")),
            ),
        ];
        kv_list(rows, cx).into_any_element()
    }

    fn render_audit(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = crate::i18n::locale(cx);
        let events = settings::global(cx).audit_events;
        let total = events.len() as u64;
        let page = crate::components::clamp_page(self.audit_page, total, AUDIT_PAGE_SIZE);
        let page_count = crate::components::page_count(total, AUDIT_PAGE_SIZE);
        let start = page.saturating_sub(1) * AUDIT_PAGE_SIZE;
        let rows: Vec<&crate::settings::AuditEvent> =
            events.iter().skip(start).take(AUDIT_PAGE_SIZE).collect();
        let body = if rows.is_empty() {
            div()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .child(t("monitoring.auditEmpty", locale))
                .into_any_element()
        } else {
            v_flex()
                .w_full()
                .children(rows.into_iter().map(|event| {
                    let time = format_audit_time(event.at_ms);
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_3()
                        .py(px(6.))
                        .border_b_1()
                        .border_color(theme.table_row_border)
                        .child(
                            div()
                                .w(px(180.))
                                .flex_shrink_0()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(time)),
                        )
                        .child(
                            div()
                                .w(px(110.))
                                .flex_shrink_0()
                                .text_size(px(12.))
                                .text_color(theme.foreground)
                                .child(SharedString::from(crate::format::audit_kind_label(
                                    &event.kind,
                                    locale,
                                ))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.))
                                .text_color(theme.foreground)
                                .child(SharedString::from(event.summary.clone())),
                        )
                }))
                .into_any_element()
        };
        let pager_row = h_flex()
            .items_center()
            .gap_2()
            .pt(px(8.))
            .child(
                Button::new("monitoring-audit-prev")
                    .label(t("monitoring.pagerPrev", locale))
                    .xsmall()
                    .ghost()
                    .disabled(page <= 1)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.audit_page = this.audit_page.saturating_sub(1).max(1);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(crate::i18n::tf_args(
                        "monitoring.pagerLabel",
                        locale,
                        &[&page, &page_count],
                    ))),
            )
            .child(
                Button::new("monitoring-audit-next")
                    .label(t("monitoring.pagerNext", locale))
                    .xsmall()
                    .ghost()
                    .disabled(page >= page_count)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.audit_page = this.audit_page.saturating_add(1);
                        cx.notify();
                    })),
            );
        card(cx)
            .child(card_head(
                t("monitoring.audit", locale),
                Some(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(crate::format::count(
                            Some(total as f64),
                            t("common.emptyValue", locale),
                        )))
                        .into_any_element(),
                ),
                cx,
            ))
            .child(
                card_body(crate::settings::global(cx).density.is_dense())
                    .child(body)
                    .child(pager_row),
            )
    }

    fn render_stat_cards(&self, cx: &Context<Self>) -> impl IntoElement {
        let qps = self.qps.back().map(|point| point.value).unwrap_or(0.0);
        let latency = self.latency.back().map(|point| point.value).unwrap_or(0.0);
        let cpu = pick(&self.system, &["cpu_usage_percent"]);
        let locale = crate::i18n::locale(cx);
        let label = |key: &'static str| SharedString::from(t(key, locale));
        let mem = self
            .system
            .get("memory_usage")
            .and_then(|usage| {
                let used = usage.get("used_bytes")?.as_f64()?;
                let total = usage.get("total_bytes")?.as_f64()?;
                (total > 0.0).then(|| used / total * 100.0)
            })
            .or_else(|| pick(&self.system, &["memory_usage_percent"]));

        let empty = crate::i18n::t("common.emptyValue", locale);
        let value =
            |number: Option<i64>| crate::format::count(number.map(|value| value as f64), empty);

        kpi_grid(
            vec![
                Kpi::new(
                    label("monitoring.kpiSpaces"),
                    value(number(&self.database, &["space_count"])),
                ),
                Kpi::new(
                    label("monitoring.kpiVertices"),
                    value(number(&self.database, &["total_vertices"])),
                ),
                Kpi::new(
                    label("monitoring.kpiEdges"),
                    value(number(&self.database, &["total_edges"])),
                ),
                Kpi::new(
                    label("monitoring.kpiActiveQueries"),
                    value(
                        number(&self.database, &["active_queries"])
                            .or_else(|| number(&self.queries, &["active_queries"])),
                    ),
                ),
                Kpi::new(
                    label("monitoring.kpiQps"),
                    crate::format::number(Some(qps), 2, empty),
                ),
                Kpi::new(
                    label("monitoring.kpiAvgLatency"),
                    format!("{} ms", crate::format::number(Some(latency), 1, empty)),
                ),
                Kpi::new(
                    label("monitoring.kpiCpu"),
                    crate::format::percent(cpu, 1, empty),
                )
                .tone(if cpu.map(|value| value >= 80.0).unwrap_or(false) {
                    Tone::Danger
                } else {
                    Tone::Neutral
                }),
                Kpi::new(
                    label("monitoring.kpiMemory"),
                    crate::format::percent(mem, 1, empty),
                )
                .tone(if mem.map(|value| value >= 80.0).unwrap_or(false) {
                    Tone::Danger
                } else {
                    Tone::Neutral
                }),
            ],
            cx,
        )
    }
}

impl Focusable for MonitoringPanel {
    fn focus_handle(&self, _cx: &App) -> gpui_kit::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for MonitoringPanel {}

impl gpui_kit::base::dock::Panel for MonitoringPanel {
    fn panel_name(&self) -> &'static str {
        Self::PANEL_NAME
    }
}

impl gpui_kit::component::dock::Panel for MonitoringPanel {
    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(crate::i18n::t("nav.monitoring", crate::i18n::locale(cx)).into())
    }
}

impl Render for MonitoringPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = crate::i18n::locale(cx);

        let status_text = if self.loading {
            crate::i18n::t("monitoring.refreshing", locale)
        } else if self.stream_live {
            crate::i18n::t("monitoring.streamLive", locale)
        } else {
            crate::i18n::t("monitoring.idle", locale)
        };
        let mut actions_row = h_flex()
            .flex_wrap()
            .min_w_0()
            .justify_end()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(status_text)),
            );
        for range in [
            TimeRange::Live,
            TimeRange::FiveMinutes,
            TimeRange::FifteenMinutes,
            TimeRange::OneHour,
        ] {
            actions_row = actions_row.child(
                Button::new(SharedString::from(format!(
                    "monitoring-range-{}",
                    range.label_key()
                )))
                .label(crate::i18n::t(range.label_key(), locale))
                .small()
                .ghost()
                .selected(self.time_range == range)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.time_range = range;
                    cx.notify();
                })),
            );
        }
        let actions = actions_row
            .child(
                Button::new("monitoring-auto")
                    .label(crate::i18n::t(
                        if self.auto_refresh {
                            "monitoring.pause"
                        } else {
                            "monitoring.resume"
                        },
                        locale,
                    ))
                    .small()
                    .ghost()
                    .selected(self.auto_refresh)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.auto_refresh = !this.auto_refresh;
                        if this.auto_refresh {
                            this.spawn_loop(cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("monitoring-refresh")
                    .icon(IconName::RefreshCw)
                    .small()
                    .ghost()
                    .disabled(self.loading)
                    .accessibility_label(crate::i18n::t("common.refresh", crate::i18n::locale(cx)))
                    .tooltip(crate::i18n::t("common.refresh", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .into_any_element();

        v_flex()
            .id("monitoring-panel")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(panel_header(
                SharedString::from(crate::i18n::t("nav.monitoring", locale)),
                None,
                Some(actions),
                cx,
            ))
            .when_some(self.message.clone(), |panel, message| {
                panel.child(
                    div()
                        .px(px(crate::metrics::PAGE_PAD_X))
                        .py(px(8.))
                        .child(Alert::error("monitoring-error", message).small()),
                )
            })
            .child({
                let freeze_action = Button::new("monitoring-freeze")
                    .label(crate::i18n::t(
                        "monitoring.triggerFreeze",
                        crate::i18n::locale(cx),
                    ))
                    .small()
                    .ghost()
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_freeze = true;
                        cx.notify();
                    }))
                    .into_any_element();

                page_body("monitoring-body", cx).child(page_column().child(
                    if self.loading && self.overview.is_null() {
                        card(cx)
                            .child(card_body(false).child(skeleton_rows(6, cx)))
                            .into_any_element()
                    } else {
                        card_stack()
                            .children([
                                self.render_stat_cards(cx).into_any_element(),
                                card(cx)
                                    .child(card_head(
                                        crate::i18n::t(
                                            "monitoring.thresholds",
                                            crate::i18n::locale(cx),
                                        ),
                                        None,
                                        cx,
                                    ))
                                    .child(
                                        card_body(crate::settings::global(cx).density.is_dense())
                                            .child(self.render_thresholds(cx)),
                                    )
                                    .into_any_element(),
                                card(cx)
                                    .child(card_head(
                                        crate::i18n::tf(
                                            "monitoring.slowQueries",
                                            crate::i18n::locale(cx),
                                            self.slow_rows(cx).len(),
                                        ),
                                        None,
                                        cx,
                                    ))
                                    .child(
                                        card_body(crate::settings::global(cx).density.is_dense())
                                            .child(self.render_slow_queries(cx)),
                                    )
                                    .into_any_element(),
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .child(self.render_chart(
                                        crate::i18n::t(
                                            "monitoring.qpsTitle",
                                            crate::i18n::locale(cx),
                                        ),
                                        "qps",
                                        &self.qps,
                                        theme.info,
                                        cx,
                                    ))
                                    .child(self.render_chart(
                                        crate::i18n::t(
                                            "monitoring.latencyTitle",
                                            crate::i18n::locale(cx),
                                        ),
                                        "ms",
                                        &self.latency,
                                        theme.primary,
                                        cx,
                                    ))
                                    .into_any_element(),
                                self.section_card(
                                    crate::i18n::t("monitoring.overview", crate::i18n::locale(cx)),
                                    &self.overview,
                                    cx,
                                ),
                                self.section_card(
                                    crate::i18n::t(
                                        "monitoring.searchStats",
                                        crate::i18n::locale(cx),
                                    ),
                                    &self.search,
                                    cx,
                                ),
                                card(cx)
                                    .child(card_head(
                                        crate::i18n::t(
                                            "monitoring.freezeStats",
                                            crate::i18n::locale(cx),
                                        ),
                                        Some(freeze_action),
                                        cx,
                                    ))
                                    .when(self.confirm_freeze, |area| {
                                        area.child(
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .px(px(24.))
                                                .pt(px(12.))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .text_size(px(12.))
                                                        .text_color(theme.warning)
                                                        .child(SharedString::from(crate::i18n::t(
                                                            "monitoring.confirmFreeze",
                                                            crate::i18n::locale(cx),
                                                        ))),
                                                )
                                                .child(
                                                    Button::new("monitoring-freeze-confirm")
                                                        .label(crate::i18n::t(
                                                            "monitoring.confirm",
                                                            crate::i18n::locale(cx),
                                                        ))
                                                        .small()
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.trigger_freeze(window, cx);
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("monitoring-freeze-cancel")
                                                        .label(crate::i18n::t(
                                                            "monitoring.cancel",
                                                            crate::i18n::locale(cx),
                                                        ))
                                                        .small()
                                                        .ghost()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_freeze = false;
                                                            cx.notify();
                                                        })),
                                                ),
                                        )
                                    })
                                    .child(
                                        card_body(crate::settings::global(cx).density.is_dense())
                                            .child(self.render_freeze(cx)),
                                    )
                                    .into_any_element(),
                                self.scalar_card(
                                    crate::i18n::t(
                                        "monitoring.currentSession",
                                        crate::i18n::locale(cx),
                                    ),
                                    &self.session,
                                    cx,
                                ),
                                self.scalar_card(
                                    crate::i18n::t(
                                        "monitoring.migrationStats",
                                        crate::i18n::locale(cx),
                                    ),
                                    &self.migration,
                                    cx,
                                ),
                                card(cx)
                                    .child(card_head(
                                        crate::i18n::t(
                                            "monitoring.retrieval",
                                            crate::i18n::locale(cx),
                                        ),
                                        None,
                                        cx,
                                    ))
                                    .child(
                                        card_body(crate::settings::global(cx).density.is_dense())
                                            .child(self.render_retrieval(cx)),
                                    )
                                    .into_any_element(),
                                self.render_audit(cx).into_any_element(),
                            ])
                            .into_any_element()
                    },
                ))
            })
    }
}

/// Push one sample, keeping the ring buffer bounded.
fn push_point(series: &mut VecDeque<MetricPoint>, value: Option<f64>) {
    let index = series.back().map(|point| point.index + 1).unwrap_or(0);
    series.push_back(MetricPoint {
        index,
        value: value.unwrap_or(0.0),
        at: std::time::Instant::now(),
    });
    while series.len() > MAX_POINTS {
        series.pop_front();
    }
}

/// Points inside the active time window, newest last.
fn slice_range(points: &VecDeque<MetricPoint>, range: TimeRange) -> Vec<MetricPoint> {
    let cutoff = std::time::Instant::now()
        .checked_sub(range.window())
        .unwrap_or_else(std::time::Instant::now);
    let mut data: Vec<MetricPoint> = points
        .iter()
        .filter(|point| point.at >= cutoff)
        .cloned()
        .collect();
    if data.is_empty() {
        if let Some(last) = points.back() {
            data.push(last.clone());
        }
    }
    data
}

/// First numeric hit across candidate keys (top level and one level deep).
fn pick(payload: &serde_json::Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(value) = monitoring_service::number_at(payload, key) {
            return Some(value);
        }
        if let Some(object) = payload.as_object() {
            for (_, child) in object {
                if let Some(value) = monitoring_service::number_at(child, key) {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn number(payload: &serde_json::Value, keys: &[&str]) -> Option<i64> {
    pick(payload, keys).map(|value| value as i64)
}

/// Best-effort retrieval health snapshot, mirroring the frontend retrieval
/// service: config sections decide enabled/disabled, the index listings
/// double as reachability probes. Unknown backends stay `null`.
fn retrieval_snapshot(
    config: Option<&serde_json::Value>,
    vector: Option<&serde_json::Value>,
    fulltext: Option<&serde_json::Value>,
    locale: crate::settings::Locale,
) -> serde_json::Value {
    let section = |name: &str| config.and_then(|config| config.get(name));
    let enabled = |name: &str| {
        section(name)
            .and_then(|section| section.get("enabled"))
            .and_then(serde_json::Value::as_bool)
    };
    let count = |payload: Option<&serde_json::Value>| {
        let payload = payload?;
        if let Some(count) = payload.get("count").and_then(serde_json::Value::as_u64) {
            return Some(count);
        }
        if let Some(indexes) = payload.get("indexes").and_then(|value| value.as_array()) {
            return Some(indexes.len() as u64);
        }
        payload.as_array().map(|rows| rows.len() as u64)
    };
    let probe = |is_enabled: Option<bool>, listed: bool| {
        let key = match (is_enabled, listed) {
            (Some(false), _) => "monitoring.probeDisabled",
            (_, true) => "monitoring.probeReachable",
            (Some(true), false) => "monitoring.probeUnreachable",
            (None, false) => "common.unknown",
        };
        crate::i18n::t(key, locale).to_string()
    };
    let vector_enabled = enabled("vector");
    let fulltext_enabled = enabled("fulltext");
    serde_json::json!({
        "vector": {
            "enabled": vector_enabled,
            "engine": section("vector").and_then(|s| s.get("engine")),
            "index_count": count(vector),
            "probe": probe(vector_enabled, vector.is_some()),
        },
        "fulltext": {
            "enabled": fulltext_enabled,
            "inconsistent_count": count(fulltext),
            "probe": probe(fulltext_enabled, fulltext.is_some()),
        },
    })
}

/// Top-level scalar fields of a JSON object as key/value rows.
fn scalar_kv_rows(
    value: &serde_json::Value,
    locale: crate::settings::Locale,
) -> Vec<(SharedString, SharedString)> {
    let Some(map) = value.as_object() else {
        return Vec::new();
    };
    map.iter()
        .filter(|(_, value)| !value.is_object() && !value.is_array())
        .map(|(key, value)| {
            let empty = crate::i18n::t("common.emptyValue", locale);
            let text = match value {
                serde_json::Value::Null => empty.to_string(),
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            (SharedString::from(key.clone()), SharedString::from(text))
        })
        .collect()
}

/// First non-null scalar across candidate keys, rendered as text.
fn scalar_text(
    value: &serde_json::Value,
    keys: &[&str],
    locale: crate::settings::Locale,
) -> String {
    let empty = crate::i18n::t("common.emptyValue", locale);
    for key in keys {
        if let Some(found) = value.get(key) {
            return match found {
                serde_json::Value::Null => empty.to_string(),
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
        }
    }
    empty.to_string()
}

/// Format an epoch-millisecond timestamp as `HH:MM:SS` without external crates.
fn format_audit_time(at_ms: u64) -> String {
    let total_secs = at_ms / 1000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = (total_secs / 3600) % 24;
    format!("{hours:02}:{mins:02}:{secs:02}")
}
